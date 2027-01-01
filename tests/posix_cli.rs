//! The command line on the `Posix` back-end, chosen by `JOB_BACKEND=posix` and (with no `systemctl` on PATH) on its own:
//! scratch state under the crate's target folder, `JOBRS_TEST_UNITS=1` (prefix `jobrs-test-`, 256M cap), no systemd unit made.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Fx {
    state: PathBuf,
    work: PathBuf,
    /// A PATH folder with the few tools the runner needs and no `systemctl`.
    bin: PathBuf,
    env: Vec<(&'static str, String)>,
    ids: Vec<String>,
    _dir: common::Tmp,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Fx {
    fn new(name: &str, env: &[(&'static str, &str)]) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("posix_cli/{name}-{}-{n}", std::process::id()));
        let (state, work, bin) = (dir.join("state"), dir.join("work"), dir.join("bin"));
        for d in [&state, &work, &bin] {
            std::fs::create_dir_all(d).unwrap();
        }
        // the test's own config (common::job names it): the memory-refusal test counts on a 12 GB jobs cap, whatever the RAM
        std::fs::write(dir.join("config.toml"), "mem_cap = \"12G\"\n").unwrap();
        // `timeout` is GNU's, which macOS lacks; only a Linux-only test runs it
        let gnu: &[&str] = if cfg!(target_os = "linux") { &["timeout"] } else { &[] };
        for tool in ["sh", "bash", "nice", "sleep", "echo", "cat"].iter().chain(gnu) {
            let real = ["/usr/bin", "/bin"].iter().map(|d| PathBuf::from(d).join(tool)).find(|p| p.exists()).unwrap_or_else(|| panic!("{tool} not found"));
            std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
        }
        Fx { state, work, bin, env: env.iter().map(|(k, v)| (*k, v.to_string())).collect(), ids: vec![], _dir: dir }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(self.state.parent().unwrap());
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", &self.state)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "posix-cli-test")
            .env("TZ", "UTC");
        for (k, v) in &self.env {
            c.env(k, v.replace("@BIN@", &self.bin.display().to_string()));
        }
        c
    }

    fn write_record(&self, id: &str, text: &str) {
        let d = self.state.join("jobs");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{id}.json")), text).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn read_record(&self, id: &str) -> String {
        std::fs::read_to_string(self.state.join("jobs").join(format!("{id}.json"))).unwrap()
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    fn run(&mut self, extra: &[&str], cmd: &[&str]) -> (Output, String) {
        let mut a = vec!["run", "--why", "posix cli test", "--step", "none", "--eta", "1m", "--mem", "1G"];
        a.extend_from_slice(extra);
        a.push("--");
        a.extend_from_slice(cmd);
        let o = self.job(&a);
        let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
        if id.len() == 16 {
            self.ids.push(id.clone());
        }
        (o, id)
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        for id in &self.ids {
            let _ = self.cmd(&["stop", "--force", id]).output();
        }
    }
}

/// `job ls` shows no GPU figure, so it starts no `nvidia-smi` (0.2 s under WSL); `job top` shows one and starts it once.
/// Also: a held job's dead dependency, a record too old to be listed, is still named (`held::dead_dep`'s words).
#[test]
fn ls_starts_no_nvidia_smi_and_top_starts_one() {
    let fx = Fx::new("smi_count", &[("JOB_BACKEND", "posix"), ("PATH", "@BIN@:/usr/bin:/bin")]);
    let calls = fx.work.join("smi-calls");
    let script = format!("#!/bin/sh\necho \"$1\" >> '{}'\necho 'Fake GPU, 12, 1024, 11264, 41, 30, 20.5, 250.0, 0x0'\n", calls.display());
    job::core::exe::write_exe(&fx.bin.join("nvidia-smi"), script, 0o755).unwrap();
    let readings = || std::fs::read_to_string(&calls).map_or(0, |t| t.lines().filter(|l| l.starts_with("--query-gpu=name")).count());
    fx.write_record("0101-000000-aaaa", r#"{"id":"0101-000000-aaaa","state":"failed","why":"the old fit","submitted":1000.0,"ended":1001.0,"exit":1}"#);
    fx.write_record("0101-000000-bbbb", r#"{"id":"0101-000000-bbbb","state":"held","why":"the plot","submitted":2000.0,"after":["0101-000000-aaaa"]}"#);
    for args in [&["ls"][..], &["ls", "--all"]] {
        let o = fx.job(args);
        assert!(o.status.success(), "{}", text(&o.stderr));
        assert!(text(&o.stdout).contains("[Blocked: waits for a run that failed: the old fit] "), "{}", text(&o.stdout));
        assert_eq!(readings(), 0, "{args:?}");
    }
    let o = fx.job(&["top"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("GPU 12% "), "{}", text(&o.stdout));
    assert_eq!(readings(), 1);
}

// ---------------------------------------------------------------- CORES from the dashboard server's last reading

/// A stand-in dashboard: `answer` is the body of every `200` (None: it accepts and never answers). Returns its port and the
/// request heads it got.
fn fake_dashboard(answer: Option<String>) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            log.lock().unwrap().push(text(&buf[..n]));
            match &answer {
                Some(body) => write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap(),
                None => held.push(s),
            }
        }
    });
    (port, seen)
}

/// The state folder's name on the wire: the SHA-1 of its canonical path.
fn state_id(fx: &Fx) -> String {
    let dir = std::fs::canonicalize(&fx.state).unwrap();
    job::web::assets::sha1_hex(&[dir.as_os_str().as_encoded_bytes()])
}

/// A reading that gives job `id` 3.7 cores, the machine 42 % and one process outside any job 2.5 cores.
fn reading(state: &str, age_ms: u64, id: &str) -> String {
    serde_json::json!({"state": state, "age_ms": age_ms, "rates": {
        "jobs": {id: {"cpu_now": 370, "runnable": null, "oversub": false, "io_read": null, "io_write": null}},
        "unmanaged": [{"pid": 4242, "cpu_now": 250, "rss": 1024, "project": "fakeproj", "cmd": "a fake"}],
        "cpu_busy": 42.0}})
    .to_string()
}

/// Two running jobs whose command only sleeps, with the server's reading allowed.
struct Two {
    fx: Fx,
    known: String,
    newer: String,
}

impl Two {
    fn new(name: &str) -> Two {
        let mut fx = Fx::new(name, &[("JOB_BACKEND", "posix"), ("JOB_CORES_LOCAL", "0")]);
        let ids: Vec<String> = (0..2).map(|_| fx.run(&["--threads", "1"], &["sleep", "60"]).1).collect();
        // no dashboard listens yet: the config names a port nothing holds
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let t = Two { fx, known: ids[0].clone(), newer: ids[1].clone() };
        t.port(free);
        for _ in 0..60 {
            if text(&t.fx.job(&["ls"]).stdout).matches(" running ").count() == 2 {
                return t;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("the two jobs did not start: {}", text(&t.fx.job(&["ls"]).stdout));
    }

    fn port(&self, port: u16) {
        std::fs::write(self.fx.state.parent().unwrap().join("config.toml"), format!("mem_cap = \"12G\"\nport = {port}\n")).unwrap();
    }

    /// `job ls`: its output, stderr and the shortest wall time of three runs.
    fn ls(&self) -> (String, String, std::time::Duration) {
        let mut best: Option<(String, String, std::time::Duration)> = None;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let o = self.fx.job(&["ls"]);
            let took = t.elapsed();
            assert!(o.status.success(), "{}", text(&o.stderr));
            if best.as_ref().is_none_or(|b| took < b.2) {
                best = Some((text(&o.stdout), text(&o.stderr), took));
            }
        }
        best.unwrap()
    }
}

/// The CORES cell of job `id`: the column after TIME, itself after the state.
fn cores(out: &str, id: &str) -> String {
    let line = out.lines().find(|l| l.starts_with(id)).unwrap_or_else(|| panic!("{id} not listed: {out}"));
    line.split_once(" running ").unwrap().1.split_whitespace().nth(1).unwrap().to_string()
}

/// The CORES cell shows that `job ls` measured job `id` itself: a number, and not the 3.7 of [`reading`]. The number is not
/// compared: the job is its runner and `sleep`, and the runner's own wake-ups and readings can show as 0.1 on a busy machine.
fn assert_measured(out: &str, id: &str) {
    let c = cores(out, id);
    assert!(c.parse::<f64>().is_ok() && c != "3.7", "CORES {c:?} is not a local measurement: {out}");
}

const WINDOW: std::time::Duration = std::time::Duration::from_millis(600);

#[test]
fn ls_and_top_print_a_fresh_server_reading_without_sleeping() {
    let two = Two::new("cores_fresh");
    let (port, seen) = fake_dashboard(Some(reading(&state_id(&two.fx), 2900, &two.known)));
    two.port(port);
    let (out, err, took) = two.ls();
    assert_eq!(cores(&out, &two.known), "3.7", "{out}");
    // a job the reading has not seen shows what a job with no second reading shows
    assert_eq!(cores(&out, &two.newer), "-", "{out}");
    assert!(out.contains("unmanaged heavy processes (not under `job`): fakeproj pid 4242 2.5 cores"), "{out}");
    assert_eq!(err, "");
    assert!(took < std::time::Duration::from_millis(300), "{took:?}");
    let head = seen.lock().unwrap()[0].clone();
    assert!(head.starts_with("GET /api/cores HTTP/1.1\r\n") && head.contains("X-Not-A-Viewer: 1\r\n"), "{head}");
    let top = text(&two.fx.job(&["top"]).stdout);
    assert!(top.starts_with("CPU 42% of "), "{top}");
    assert_eq!(cores(&top, &two.known), "3.7", "{top}");
}

#[test]
fn ls_takes_a_reading_7_4_s_old() {
    // 7.4 s: more than the server's slow period of 5 s plus its 0.6 s sample, under the 7.5 s limit
    let two = Two::new("cores_old_enough");
    let (port, _) = fake_dashboard(Some(reading(&state_id(&two.fx), 7400, &two.known)));
    two.port(port);
    let (out, err, took) = two.ls();
    assert_eq!((cores(&out, &two.known).as_str(), err.as_str()), ("3.7", ""), "{out}");
    assert!(took < std::time::Duration::from_millis(300), "{took:?}");
}

/// A running `job serve`, killed when dropped.
struct Served(std::process::Child);

impl Drop for Served {
    fn drop(&mut self) {
        // fallback: a server that already ended needs no kill
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ten_ls_on_an_unviewed_server_take_its_reading() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let two = Two::new("cores_burst");
    // `job serve` on an ephemeral port; its first stdout line is its address, and nobody views it
    let mut serve = Served(two.fx.cmd(&["serve", "--port", "0"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    let mut out = BufReader::new(serve.0.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    let port: u16 = first.trim().rsplit(':').next().unwrap().parse().unwrap_or_else(|e| panic!("no port in {first:?}: {e}"));
    two.port(port);
    // 10 calls 1.7 s apart span three slow periods, so the readings have every age up to 5 s, all within the 7.5 s limit
    let took: Vec<std::time::Duration> = (0..10)
        .map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(1700));
            let t = std::time::Instant::now();
            let o = two.fx.job(&["ls"]);
            let took = t.elapsed();
            assert!(o.status.success() && o.stderr.is_empty(), "{}", text(&o.stderr));
            took
        })
        .collect();
    assert!(took.iter().filter(|t| **t >= WINDOW).count() <= 1, "{took:?}");
}

#[test]
fn ls_takes_its_own_readings_when_the_servers_is_of_no_use() {
    let two = Two::new("cores_unused");
    let mine = state_id(&two.fx);
    // older than 7.5 s, and a dashboard of another state folder: both quiet, both measured
    for body in [reading(&mine, 7600, &two.known), reading("0000", 0, &two.known)] {
        let (port, seen) = fake_dashboard(Some(body));
        two.port(port);
        let (out, err, took) = two.ls();
        assert_measured(&out, &two.known);
        assert_eq!(err, "", "{out}");
        assert!(took >= WINDOW, "{took:?}");
        assert!(!seen.lock().unwrap().is_empty());
    }
    // an answer that cannot be read is named
    let (port, _) = fake_dashboard(Some("{\"state\": 1}".into()));
    two.port(port);
    let (out, err, _) = two.ls();
    assert_measured(&out, &two.known);
    assert_eq!(err.matches("job: fallback #1 (dashboard CPU reading): ").count(), 1, "{err}");
}

#[test]
fn a_hung_dashboard_costs_ls_no_more_than_the_timeout_and_is_counted_once() {
    let two = Two::new("cores_hung");
    // nothing listens: today's path, and nothing said
    let (out, err, none) = two.ls();
    assert_measured(&out, &two.known);
    assert_eq!(err, "", "{out}");
    assert!(none >= WINDOW, "{none:?}");
    let (port, seen) = fake_dashboard(None);
    two.port(port);
    let (out, err, hung) = two.ls();
    assert_measured(&out, &two.known);
    assert_eq!(err, "job: fallback #1 (dashboard CPU reading): no answer within 150 ms; using two readings 0.6 s apart\n");
    assert!(!seen.lock().unwrap().is_empty());
    // the 150 ms timeout, and as much again for a busy machine
    assert!(hung < none + std::time::Duration::from_millis(300), "{hung:?} against {none:?}");
}

#[test]
fn the_switch_keeps_ls_from_asking_the_dashboard() {
    let two = Two::new("cores_switch");
    let (port, seen) = fake_dashboard(Some(reading(&state_id(&two.fx), 0, &two.known)));
    two.port(port);
    let o = two.fx.cmd(&["ls"]).env("JOB_CORES_LOCAL", "1").output().unwrap();
    assert_measured(&text(&o.stdout), &two.known);
    assert!(seen.lock().unwrap().is_empty());
    let o = two.fx.cmd(&["ls"]).env("JOB_CORES_LOCAL", "yes").output().unwrap();
    assert!(!o.status.success() && text(&o.stderr).contains("JOB_CORES_LOCAL"), "{}", text(&o.stderr));
}

#[test]
fn forced_posix_runs_waits_shows_and_lists() {
    let mut fx = Fx::new("forced", &[("JOB_BACKEND", "posix")]);
    let (o, id) = fx.run(&["--wait"], &["echo", "hello posix"]);
    let out = text(&o.stdout);
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    assert!(out.contains(&format!("{id} done exit=0")), "{out}");
    let logs = text(&fx.job(&["logs", &id]).stdout);
    assert!(logs.contains("### $ echo 'hello posix'\nhello posix\n") && logs.contains(" done (exit 0) after "), "{logs}");
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["state"].as_str(), show["exit"].as_i64(), show["unit_prefix"].as_str()), (Some("done"), Some(0), Some("jobrs-test-")));
    assert!(show["cpu_sec"].is_number() && show["mem_peak"].is_number(), "{show}");
    assert!(show["cgroup"].as_str().unwrap().starts_with("posix:"), "{show}");
    assert!(fx.state.join("posix").is_dir(), "pid files live in the state folder");
    let ls = text(&fx.job(&["ls", "-a"]).stdout);
    assert!(ls.contains(&id) && ls.contains("done"), "{ls}");
}

#[test]
fn forced_posix_pauses_resumes_and_stops() {
    let mut fx = Fx::new("pause", &[("JOB_BACKEND", "posix")]);
    let (o, id) = fx.run(&[], &["sleep", "60"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    for _ in 0..60 {
        if text(&fx.job(&["ls"]).stdout).contains("running") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(text(&fx.job(&["pause", &id]).stdout), format!("{id} paused (CPU released, memory kept; `job resume {id}` continues it)\n"));
    assert_eq!(text(&fx.job(&["resume", &id]).stdout), format!("{id} resumed\n"));
    let s = fx.job(&["stop", &id]);
    assert!(s.status.success(), "{}{}", text(&s.stdout), text(&s.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["state"].as_str(), Some("stopped"), "{show}");
}

// Linux only: macOS has no systemd, and says so in another text
#[cfg(target_os = "linux")]
#[test]
fn a_forced_systemd_that_cannot_be_reached_is_an_error_naming_it() {
    // no systemctl on PATH: systemd --user cannot answer
    let fx = Fx::new("no_systemd_forced", &[("JOB_BACKEND", "systemd"), ("PATH", "@BIN@")]);
    let o = fx.job(&["ls"]);
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("JOB_BACKEND=systemd, but systemd --user is not reachable"), "{err}");
}

// Linux only: macOS has no systemd, and says so in another text
#[cfg(target_os = "linux")]
#[test]
fn an_unreachable_systemd_that_is_not_forced_is_an_error_and_no_job_record_changes() {
    // A machine booted with systemd whose `systemctl` is not found: the call stops and names the cause and the way out.
    // (A machine not booted with systemd, such as a container, picks Posix by itself; `choose.rs` tests that case.)
    assert!(std::path::Path::new("/run/systemd/system").is_dir(), "this test needs a machine booted with systemd");
    let fx = Fx::new("no_systemd_auto", &[("PATH", "@BIN@")]);
    // a running job of the systemd back-end (record without a back-end key; the test build's unit prefix, which a Posix build would have claimed)
    let rec = format!(
        r#"{{"id":"1217-070000-aaaa","state":"running","submitted":{0},"started":{0},"name":"theirs","cmd":"sleep 1","project":"p","unit_prefix":"jobrs-test-","cgroup":"/user.slice/jobrs-test.slice/jobrs-test-1217-070000-aaaa.service"}}"#,
        job::core::when::now() - 120.0
    );
    fx.write_record("1217-070000-aaaa", &rec);
    let o = fx.job(&["ls"]);
    assert!(!o.status.success(), "{}", text(&o.stdout));
    let err = text(&o.stderr);
    assert!(err.contains("not reachable") && err.contains("JOB_BACKEND=posix"), "{err}");
    assert!(fx.read_record("1217-070000-aaaa").contains("\"running\""), "the systemd job was left alone");
}

#[test]
fn a_bad_back_end_name_is_an_error() {
    let fx = Fx::new("bad_name", &[("JOB_BACKEND", "launchd")]);
    let o = fx.job(&["ls"]);
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("use `posix` or `systemd`"), "{}", text(&o.stderr));
}

#[test]
fn serve_and_memguard_say_which_back_end_they_chose_on_their_first_line() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let fx = Fx::new("first_line", &[("JOB_BACKEND", "posix")]);
    // `job serve` on an ephemeral port (never 8765-8767 or 8790); the line goes to stderr, before the address on stdout
    let mut serve = fx.cmd(&["serve", "--port", "0"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut first = String::new();
    BufReader::new(serve.stderr.take().unwrap()).read_line(&mut first).unwrap();
    serve.kill().unwrap();
    serve.wait().unwrap();
    assert_eq!(first.trim(), "job serve: back-end: Posix (forced by JOB_BACKEND=posix)");
    let mut guard = fx.cmd(&["memguard"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut first = String::new();
    BufReader::new(guard.stderr.take().unwrap()).read_line(&mut first).unwrap();
    guard.kill().unwrap();
    guard.wait().unwrap();
    assert_eq!(first.trim(), "job memguard: back-end: Posix (forced by JOB_BACKEND=posix)");
}

/// job.py `log_refusal` (tests/test_memguard.py `test_refusals_are_logged`): each memory refusal of `job run` and of `job start` leaves one
/// line in `refusals.jsonl` with `t`, `how`, `project`, `id` and `why`. Expected `how`, `project` and `id` are Python's: `run` has the
/// project of the working folder and no id; `start` has the held record's own project and id.
#[test]
fn a_memory_refusal_of_run_and_of_start_leaves_a_line_in_refusals_jsonl() {
    let mut fx = Fx::new("refusals", &[("JOB_BACKEND", "posix")]);
    let refusals = |fx: &Fx| -> Vec<serde_json::Value> {
        std::fs::read_to_string(fx.state.join("refusals.jsonl")).map(|t| t.lines().map(|l| serde_json::from_str(l).unwrap()).collect()).unwrap_or_default()
    };
    assert!(refusals(&fx).is_empty());
    // run: far more than the machine has, so it can never fit
    let (o, _) = fx.run(&["--mem", "900000G"], &["echo", "x"]);
    assert_eq!(o.status.code(), Some(1), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(text(&o.stderr).contains("job run: refused: this job needs"), "{}", text(&o.stderr));
    let got = refusals(&fx);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0]["how"].as_str(), got[0]["id"].is_null()), (Some("run"), true), "{}", got[0]);
    assert!(got[0]["project"].is_string() && got[0]["t"].as_f64().unwrap() > 1e9, "{}", got[0]);
    assert!(got[0]["why"].as_str().unwrap().contains("can never fit"), "{}", got[0]);
    // start: 11 GB of the 12 GB cap are kept for a job that has just started, so a held 2 GB job is refused
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    fx.write_record(
        "1218-000000-bbbb",
        &format!(r#"{{"id":"1218-000000-bbbb","name":"just started","project":"demo","state":"running","cmd":"sleep 1","cwd":"/tmp","started":{now},"submitted":{now},"mem_need":{},"cgroup":"posix:none","after":[],"slice":"jobs-demo.slice"}}"#, 11u64 << 30),
    );
    fx.write_record(
        "1218-000001-aaaa",
        r#"{"id":"1218-000001-aaaa","name":"held","project":"demo","state":"held","cmd":"echo x","cwd":"/tmp","mem_limit":"2G","submitted":1.0,"after":[],"gpu":false,"threads":1,"nice":10,"slice":"jobs-demo.slice","log":"/tmp/none.log","why":"t","by":"t"}"#,
    );
    std::fs::create_dir_all(fx.state.join("env")).unwrap();
    std::fs::write(fx.state.join("env/1218-000001-aaaa.json"), "{}").unwrap();
    let o = fx.job(&["start", "1218-000001-aaaa"]);
    assert_eq!(o.status.code(), Some(1), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(format!("{}{}", text(&o.stdout), text(&o.stderr)).contains("refused: too little memory"), "{}{}", text(&o.stdout), text(&o.stderr));
    let got = refusals(&fx);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!((got[1]["how"].as_str(), got[1]["project"].as_str(), got[1]["id"].as_str()), (Some("start"), Some("demo"), Some("1218-000001-aaaa")), "{}", got[1]);
    assert!(got[1]["why"].as_str().unwrap().starts_with("too little memory"), "{}", got[1]);
}

#[test]
fn a_queued_run_short_of_memory_waits_in_its_runner_instead_of_being_refused() {
    let mut fx = Fx::new("queue", &[("JOB_BACKEND", "posix"), ("JOBS_MEM_CAP", "12G")]);
    // 11 GB of the 12 GB cap are kept for a job that has just started
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    fx.write_record(
        "1218-000000-bbbb",
        &format!(r#"{{"id":"1218-000000-bbbb","name":"just started","project":"demo","state":"running","cmd":"sleep 1","cwd":"/tmp","started":{now},"submitted":{now},"mem_need":{},"cgroup":"posix:none","after":[],"slice":"jobs-demo.slice"}}"#, 11u64 << 30),
    );
    let (o, _) = fx.run(&["--mem", "2G"], &["echo", "x"]);
    assert_eq!(o.status.code(), Some(1), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(text(&o.stderr).contains("refused: too little memory") && text(&o.stderr).contains("--queue"), "{}", text(&o.stderr));
    let (o, id) = fx.run(&["--mem", "2G", "--queue"], &["echo", "after the wait"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let show = |fx: &Fx| -> serde_json::Value { serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap() };
    let until = |fx: &Fx, state: &str| {
        for _ in 0..200 {
            let r = show(fx);
            if r["state"] == state {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{id} never reached {state}: {}", show(fx));
    };
    let r = until(&fx, "waiting");
    assert!(r["mem_wait"].as_str().unwrap().starts_with("too little memory"), "{r}");
    std::fs::remove_file(fx.state.join("jobs/1218-000000-bbbb.json")).unwrap();
    until(&fx, "done");
    // a job that can never fit is refused all the same
    let (o, _) = fx.run(&["--mem", "900000G", "--queue"], &["echo", "x"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("can never fit"), "{}", text(&o.stderr));
    let (o, _) = fx.run(&["--queue", "--force-mem"], &["echo", "x"]);
    assert!(text(&o.stderr).contains("--queue and --force-mem"), "{}{}", text(&o.stdout), text(&o.stderr));
}

/// A job asking for the whole cap starts while another job's runner is alive but still waiting (here for a held job).
#[test]
fn a_whole_cap_job_starts_while_only_waiting_jobs_hold_memory() {
    let mut fx = Fx::new("wholecap", &[("JOB_BACKEND", "posix"), ("JOBS_MEM_CAP", "300M")]);
    let (o, dep) = fx.run(&["--mem", "100M", "--hold"], &["echo", "dep"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let (o, waiter) = fx.run(&["--mem", "100M", "--after", &dep], &["echo", "later"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let show = |fx: &Fx, id: &str| -> serde_json::Value { serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap() };
    let until = |fx: &Fx, id: &str, state: &str| {
        for _ in 0..200 {
            if show(fx, id)["state"] == state {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{id} never reached {state}: {}", show(fx, id));
    };
    until(&fx, &waiter, "waiting");
    let (o, whole) = fx.run(&["--mem", "300M"], &["echo", "whole"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    until(&fx, &whole, "done");
}

/// A job started with `--after` says in `job ls` and in the status data what it waits for and when that ends. Expected
/// texts are written from the rule: the first unfinished job, its why, its time left (eta 10m less a few seconds), the rest.
#[cfg(target_os = "linux")]
#[test]
fn a_chained_job_says_what_it_waits_for() {
    let mut f = Fx::new("afterwhy", &[("JOB_BACKEND", "posix")]);
    let (_, a) = f.run(&["--eta", "10m", "--why", "first fit"], &["sleep", "120"]);
    let (_, b) = f.run(&["--after", &a, "--why", "second fit"], &["echo", "b"]);
    let (_, c) = f.run(&["--after", &a, "--after", &b, "--why", "third fit"], &["echo", "c"]);
    let (_, d) = f.run(&["--after", &b, "--why", "fourth fit"], &["echo", "d"]);
    let want_b = format!("waits for {a} (first fit) to end, about 10 min left");
    let want_c = format!("waits for {a} (first fit) to end, about 10 min left; and 1 more");
    let want_d = format!("waits for {b} (second fit) to end; that job is queued itself");
    let row = |out: &str, id: &str| out.lines().find(|l| l.starts_with(id)).unwrap_or_else(|| panic!("no {id} in {out}")).to_string();
    let why_of = |rows: &serde_json::Value, id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap()["after_wait"].clone();
    let json = |f: &Fx, args: &[&str]| -> serde_json::Value { serde_json::from_str(&text(&f.job(args).stdout)).unwrap() };
    let t = std::time::Instant::now();
    loop {
        let out = text(&f.job(&["ls"]).stdout);
        if row(&out, &b).contains(&want_b) && row(&out, &c).contains(&want_c) && row(&out, &d).contains(&want_d) {
            assert!(row(&out, &b).contains(&format!("[{want_b}] ")), "{out}");
            break;
        }
        assert!(t.elapsed().as_secs() < 30, "no waiting reason in:\n{out}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let since = text(&f.job(&["ls", "--since", "1h"]).stdout);
    assert!(row(&since, &c).contains(&format!("[{want_c}] ")), "{since}");
    let rows = json(&f, &["ls", "--json"]);
    assert_eq!(why_of(&rows, &d), want_d.as_str());
    let status = json(&f, &["json"]);
    assert_eq!(why_of(&status["jobs"], &b), want_b.as_str());
    // the job it waits for is stopped: the chained job is skipped, as before, and says no waiting reason
    assert!(f.job(&["stop", "--force", &a]).status.success());
    assert!(f.job(&["wait", &b]).status.code().is_some());
    let r: serde_json::Value = serde_json::from_str(&f.read_record(&b)).unwrap();
    assert_eq!((r["state"].as_str(), r.get("after_wait")), (Some("skipped"), None), "{r}");
}

/// The words `job show` and `job ls` give an ended job.
#[cfg(target_os = "linux")]
fn state_of(fx: &Fx, id: &str) -> (String, String) {
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap();
    let ls = text(&fx.job(&["ls", "-a"]).stdout);
    let row = ls.lines().find(|l| l.starts_with(id)).unwrap_or_else(|| panic!("no row for {id}: {ls}"));
    (show["state"].as_str().unwrap().to_string(), row.to_string())
}

// The two past cases, as gates ran: a gate whose checks said no, and one stopped by a stale page reference.
#[cfg(target_os = "linux")]
#[test]
fn a_gate_that_says_no_and_a_gate_with_a_broken_setup_read_apart() {
    let mut fx = Fx::new("gates", &[("JOB_BACKEND", "posix")]);
    let (no, no_id) = fx.run(&["--wait", "--check"], &["sh", "-c", "echo 'GATE FAILED: 6 of 7 checks passed'; exit 1"]);
    let stale = "echo 'setup broken: stale page reference web/index.html'; exit \"${JOB_SETUP_BROKEN_EXIT:-78}\"";
    let (bad, bad_id) = fx.run(&["--wait", "--check"], &["sh", "-c", stale]);
    assert_eq!((state_of(&fx, &no_id).0, state_of(&fx, &bad_id).0), ("check-no".into(), "badsetup".into()));
    // `job ls` says both in words
    assert!(state_of(&fx, &no_id).1.contains(" check said no "), "{}", state_of(&fx, &no_id).1);
    assert!(state_of(&fx, &bad_id).1.contains(" setup broken "), "{}", state_of(&fx, &bad_id).1);
    assert_eq!((no.status.code(), bad.status.code()), (Some(1), Some(78)), "job wait stays non-zero");
    assert!(text(&no.stdout).contains("check said no: "), "{}", text(&no.stdout));
    assert!(text(&bad.stdout).contains("\nsetup broken: stale page reference web/index.html\n"), "{}", text(&bad.stdout));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &bad_id]).stdout).unwrap();
    assert_eq!(show["reason"].as_str(), Some("setup broken: stale page reference web/index.html"), "{show}");
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_check_job_reads_78_126_and_127_as_a_broken_setup() {
    let mut fx = Fx::new("codes", &[("JOB_BACKEND", "posix")]);
    for (cmd, check, want) in [
        ("exit 126", true, "badsetup"),
        ("/nonexistent-program", true, "badsetup"),
        ("test \"$JOB_SETUP_BROKEN_EXIT\" = 78 && exit 78", true, "badsetup"),
        ("exit 1", false, "failed"),
        ("exit 78", false, "failed"),
        ("exit 127", false, "failed"),
        ("timeout 0.2 sleep 5", true, "failed"), // timeout's 124
        ("kill -SEGV $$", true, "failed"),
    ] {
        let flags: &[&str] = if check { &["--wait", "--check"] } else { &["--wait"] };
        let (o, id) = fx.run(flags, &["bash", "-c", cmd]);
        assert_eq!(state_of(&fx, &id).0, want, "{cmd} check={check}: {}", text(&o.stdout));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_job_after_a_said_no_or_broken_one_is_skipped() {
    let mut fx = Fx::new("chain", &[("JOB_BACKEND", "posix")]);
    for code in ["exit 1", "exit 78"] {
        let (_, first) = fx.run(&["--wait", "--check"], &["sh", "-c", code]);
        let (o, next) = fx.run(&["--wait", "--after", &first], &["echo", "deployed"]);
        assert_eq!(state_of(&fx, &next).0, "skipped", "{code}: {}", text(&o.stdout));
        assert!(!o.status.success(), "{code}");
    }
}

// The expected states and words are the spec's (plan/specs/expectfail.md), one case per outcome.
#[cfg(target_os = "linux")]
#[test]
fn a_check_expected_to_fail_that_says_no_ends_done() {
    let mut fx = Fx::new("expno", &[("JOB_BACKEND", "posix")]);
    let (o, id) = fx.run(&["--wait", "--check", "--expect-fail"], &["sh", "-c", "echo 'GATE FAILED'; exit 1"]);
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}{}", text(&o.stderr));
    assert!(out.contains("\nsaid no, as expected\n"), "{out}");
    let r: serde_json::Value = serde_json::from_str(&fx.read_record(&id)).unwrap();
    assert_eq!((r["state"].as_str(), r["exit"].as_i64(), r["expect_fail"].as_bool(), r["expected_no"].as_bool()), (Some("done"), Some(1), Some(true), Some(true)), "{r}");
    let row = state_of(&fx, &id).1;
    assert!(row.contains(" done ") && row.contains("[said no, as expected] "), "{row}");
    let rows: serde_json::Value = serde_json::from_str(&text(&fx.job(&["ls", "--json"]).stdout)).unwrap();
    assert_eq!(rows[0]["expected_no"].as_bool(), Some(true), "{rows}");
    // done: a job after it runs
    let (o, next) = fx.run(&["--wait", "--after", &id], &["echo", "deployed"]);
    assert_eq!(state_of(&fx, &next).0, "done", "{}", text(&o.stdout));
}

#[cfg(target_os = "linux")]
#[test]
fn a_check_expected_to_fail_that_passes_is_a_no() {
    let mut fx = Fx::new("exppass", &[("JOB_BACKEND", "posix")]);
    let (o, id) = fx.run(&["--wait", "--check", "--expect-fail"], &["echo", "all fine"]);
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(1), "{out}{}", text(&o.stderr));
    assert!(out.contains("\npassed unexpectedly\n"), "{out}");
    let r: serde_json::Value = serde_json::from_str(&fx.read_record(&id)).unwrap();
    assert_eq!((r["state"].as_str(), r["exit"].as_i64(), r.get("expected_no")), (Some("check-no"), Some(0), None), "{r}");
    assert_eq!(r["reason"].as_str(), Some("passed unexpectedly"), "{r}");
    let row = state_of(&fx, &id).1;
    assert!(row.contains("[passed unexpectedly] ") && !row.contains("check said no"), "{row}");
    let (o, next) = fx.run(&["--wait", "--after", &id], &["echo", "deployed"]);
    assert_eq!(state_of(&fx, &next).0, "skipped", "{}", text(&o.stdout));
}

#[cfg(target_os = "linux")]
#[test]
fn a_check_expected_to_fail_keeps_a_broken_setup_and_a_fault() {
    let mut fx = Fx::new("expbad", &[("JOB_BACKEND", "posix")]);
    for (cmd, want) in [("exit 78", "badsetup"), ("exit 126", "badsetup"), ("exit 127", "badsetup"), ("kill -SEGV $$", "failed")] {
        let (o, id) = fx.run(&["--wait", "--check", "--expect-fail"], &["bash", "-c", cmd]);
        assert!(!o.status.success(), "{cmd}");
        let r: serde_json::Value = serde_json::from_str(&fx.read_record(&id)).unwrap();
        assert_eq!((r["state"].as_str(), r.get("expected_no")), (Some(want), None), "{cmd}: {}", text(&o.stdout));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn expect_fail_is_refused_without_check() {
    let fx = Fx::new("expref", &[("JOB_BACKEND", "posix")]);
    let o = fx.job(&["run", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G", "--expect-fail", "--", "false"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("--expect-fail needs --check"), "{}", text(&o.stderr));
    assert!(!fx.state.join("jobs").read_dir().is_ok_and(|mut d| d.next().is_some()), "a refused run leaves no record");
}

/// A fixture whose disk floor is `floor` and whose disks report what the returned file says is free.
fn floor_fx(name: &str, floor: &str, free: &str) -> (Fx, PathBuf) {
    let mut fx = Fx::new(name, &[("JOB_BACKEND", "posix")]);
    let file = fx.state.parent().unwrap().join("free");
    std::fs::write(&file, free).unwrap();
    fx.env.push(("JOBRS_TEST_FREE", file.display().to_string()));
    fx.env.push(("JOB_DISK_FLOOR", floor.to_string()));
    (fx, file)
}

const LOW: &str = "the test disk has 9.0G free, under the disk floor of 15.0G (config key disk_floor)";

#[test]
fn a_job_under_the_disk_floor_is_refused_and_no_job_is_made() {
    let (mut fx, _) = floor_fx("floor-refuse", "15G", "9G");
    for extra in [&[][..], &["--hold", "--out", "o", "--disk", "1G"], &["--force-mem"]] {
        let (o, _) = fx.run(extra, &["true"]);
        let want = format!("job run: refused: {LOW}: free space, or add --force-disk for this one job.\n");
        assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), want), "{extra:?} {}", text(&o.stdout));
    }
    assert_eq!(text(&fx.job(&["ls", "--json"]).stdout).trim(), "[]");
}

#[test]
fn a_disk_floor_refusal_names_the_project_in_the_refusal_log() {
    let (mut fx, _) = floor_fx("floor-log", "15G", "9G");
    for (extra, want) in [(&[][..], "work"), (&["--project", "demo"][..], "demo")] {
        let (o, _) = fx.run(extra, &["true"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
        let log = std::fs::read_to_string(fx.state.join("refusals.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        // the project of the working folder (`Fx`'s is `work`), or the one --project names
        assert_eq!((line["how"].as_str(), line["project"].as_str(), line["id"].is_null()), (Some("run"), Some(want), true), "{line}");
        assert!(line["why"].as_str().unwrap().starts_with(LOW), "{line}");
    }
}

#[test]
fn a_queued_run_under_the_disk_floor_is_registered_waits_and_starts_when_there_is_room() {
    let (mut fx, free) = floor_fx("floor-queue", "15G", "9G");
    let (o, id) = fx.run(&["--queue"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let show = |fx: &Fx| -> serde_json::Value { serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap() };
    let since = std::time::Instant::now();
    while show(&fx)["disk_wait"].is_null() {
        assert!(since.elapsed() < std::time::Duration::from_secs(60), "never waited: {}", show(&fx));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let rec = show(&fx);
    assert_eq!((rec["state"].as_str(), rec["disk_wait"].as_str()), (Some("waiting"), Some(format!("{LOW}: free space, or add --force-disk for this one job").as_str())), "{rec}");
    assert!(text(&fx.job(&["ls"]).stdout).contains(&format!("[Waiting for disk space: {LOW}")));
    assert!(!fx.state.join("refusals.jsonl").exists(), "a queued job is not a refusal");
    std::fs::write(&free, "100G").unwrap();
    assert!(fx.job(&["wait", &id]).status.success());
    let rec = show(&fx);
    assert_eq!((rec["state"].as_str(), rec["disk_wait"].is_null()), (Some("done"), true), "{rec}");
}

#[test]
fn a_disk_floor_that_cannot_be_read_stops_a_queued_run_with_the_read_error() {
    let (mut fx, free) = floor_fx("floor-unread", "15G", "9G");
    std::fs::remove_file(&free).unwrap();
    let (o, _) = fx.run(&["--queue"], &["true"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains(&free.display().to_string()), "{}", text(&o.stderr));
    assert_eq!(text(&fx.job(&["ls", "--json"]).stdout).trim(), "[]");
}

#[test]
fn force_disk_lets_one_job_through_and_is_on_its_record() {
    let (mut fx, _) = floor_fx("floor-force", "15G", "9G");
    let (o, id) = fx.run(&["--wait", "--force-disk"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["state"].as_str(), show["force_disk"].as_bool()), (Some("done"), Some(true)), "{show}");
    let (o, _) = fx.run(&[], &["true"]);
    assert_eq!(o.status.code(), Some(1), "the next job is refused again");
}

#[test]
fn a_disk_floor_of_0_turns_it_off() {
    let (mut fx, _) = floor_fx("floor-off", "0", "1K");
    let (o, _) = fx.run(&["--wait"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
}

#[test]
fn a_held_job_does_not_start_under_the_disk_floor() {
    let (mut fx, free) = floor_fx("floor-held", "15G", "100G");
    let (o, id) = fx.run(&["--hold", "--out", "o", "--disk", "1G"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    std::fs::write(&free, "9G").unwrap();
    let o = fx.job(&["start", &id]);
    let want = format!("refused: {LOW}: free space, or add --force-disk for this one job.\n");
    assert_eq!((o.status.code(), text(&o.stdout)), (Some(1), want), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["state"].as_str(), Some("held"), "{show}");
    let o = fx.job(&["start", "--force-disk", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(fx.job(&["wait", &id]).status.success());
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["force_disk"].as_bool(), Some(true), "{show}");
}

#[test]
fn a_disk_size_without_a_unit_is_refused_and_no_job_is_made() {
    let mut fx = Fx::new("diskbare", &[("JOB_BACKEND", "posix")]);
    let (o, _) = fx.run(&["--disk", "4"], &["true"]);
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job run: --disk 4 is 4 bytes; write a unit, for example --disk 4G\n".to_string()), "{}", text(&o.stdout));
    assert_eq!(text(&fx.job(&["ls", "--json"]).stdout).trim(), "[]");
}

/// Each state a record can hold, and whether such a job has ended: `job ls --json` and the status data say it in `has_ended`,
/// so a reader keeps no list of end states of its own. `ended` stays the time it ended.
#[test]
fn ls_json_and_the_status_say_whether_each_job_has_ended() {
    let table = [
        ("held", false), ("starting", false), ("waiting", false), ("queued", false), ("running", false), ("paused", false),
        ("done", true), ("check-no", true), ("badsetup", true), ("failed", true), ("stopped", true), ("lost", true), ("skipped", true), ("cancelled", true),
    ];
    let fx = Fx::new("has_ended", &[("JOB_BACKEND", "posix")]);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let id = |i: usize| format!("1226-000000-{i:04x}");
    for (i, (state, ended)) in table.iter().enumerate() {
        // started now: a live record this young is not yet checked for a lost process
        let end = if *ended { format!(r#","ended":{now}"#) } else { String::new() };
        fx.write_record(&id(i), &format!(r#"{{"id":"{}","name":"{state}","state":"{state}","cmd":"sleep 1","cwd":"/tmp","submitted":{now},"started":{now},"after":[]{end}}}"#, id(i)));
    }
    let json = |args: &[&str]| -> serde_json::Value {
        let o = fx.job(args);
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}{}", text(&o.stdout), text(&o.stderr)))
    };
    let (ls, status) = (json(&["ls", "--json"]), json(&["json"]));
    for (what, rows) in [("ls --json", &ls), ("json", &status["jobs"])] {
        for (i, (state, ended)) in table.iter().enumerate() {
            let r = rows.as_array().unwrap().iter().find(|r| r["id"] == id(i).as_str()).unwrap_or_else(|| panic!("{what}: no {state} row in {rows}"));
            assert_eq!((r["state"].as_str(), r["has_ended"].as_bool()), (Some(*state), Some(*ended)), "{what}: {r}");
            assert_eq!(r["ended"].as_u64(), ended.then_some(now), "{what}: {r}");
        }
    }
}

/// `job run --options-json`: every option of `job run` with whether it takes a value, so a guard outside this program keeps
/// no list of its own. The expected values are written from what each option means.
#[test]
fn run_options_json_lists_each_option_and_runs_nothing() {
    let fx = Fx::new("options_json", &[("JOB_BACKEND", "posix")]);
    let o = fx.job(&["run", "--options-json"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&o.stdout).unwrap();
    let of = |name: &str| {
        let r = rows.iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("no {name} in {rows:?}"));
        (r["takes_value"].as_bool().unwrap(), r["repeatable"].as_bool().unwrap(), r.as_object().unwrap().len())
    };
    for (name, takes_value, repeatable) in [("--step", true, false), ("--threads", true, false), ("--after", true, true), ("--fetch", true, true), ("--gpu", false, false), ("-f", false, false), ("--follow", false, false), ("--options-json", false, false)] {
        assert_eq!(of(name), (takes_value, repeatable, 3), "{name}");
    }
    // every long option the help names is listed
    let help = text(&fx.job(&["run", "--help"]).stdout);
    for line in help.lines().filter(|l| l.starts_with("  -")) {
        for name in line[2..].split("  ").next().unwrap().split(", ").map(|n| n.split(' ').next().unwrap()) {
            of(name);
        }
    }
    assert!(help.contains("--options-json"), "{help}");
    // with a command or another option it is refused, not silently left unrun
    for extra in [&["--", "echo", "x"][..], &["--gpu"][..]] {
        let o = fx.job(&[&["run", "--options-json"][..], extra].concat());
        assert_eq!(o.status.code(), Some(1), "{extra:?}: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains("--options-json"), "{}", text(&o.stderr));
    }
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().next().is_none(), "nothing registered");
}

#[test]
fn a_posix_job_says_its_disk_bytes_are_not_measured() {
    let mut fx = Fx::new("io", &[("JOB_BACKEND", "posix")]);
    let (o, id) = fx.run(&["--wait"], &["echo", "no cgroup here"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    let why = show["disk_io"].as_str().unwrap_or_else(|| panic!("no disk_io: {show}"));
    assert!(why.starts_with("not measured: ") && why.contains("posix"), "{why}");
    assert!(show.get("written_bytes").is_none() && show.get("read_bytes").is_none(), "never 0 as a stand-in: {show}");
}
