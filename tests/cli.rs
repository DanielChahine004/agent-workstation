//! The command line end to end: the release-shaped binary on a scratch state folder, with real `systemd-run` units named
//! `jobrs-test-<id>` in `jobrs-test.slice` (outside `jobs.slice`, `MemoryMax=256M`, set by `JOBRS_TEST_UNITS`).
//!
//! Safety (live PC, Python's workstation runs in daily use): scratch state under the crate's target folder; each test stops only
//! the jobs it started itself.

mod common;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// The scratch folder lies in this checkout, under `~/Code`: the first folder below it names the project.
const PROJ: &str = "agent-workstation";

struct Fx {
    state: PathBuf,
    work: PathBuf,
    /// This fixture's own unit names: job ids are unique within one state folder only, the user's unit names across all.
    prefix: String,
    ids: Vec<String>,
    _dir: common::Tmp,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("cli/{name}-{}-{n}", std::process::id()));
        // the project label comes from the folder below a project root, so the fixture owns its root and project, whatever the checkout is called
        let (state, work) = (dir.join("state"), dir.join("code").join(PROJ));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let prefix = format!("jobrs-test-cli-{}-{n}-", std::process::id());
        Fx { state, work, prefix, ids: vec![], _dir: dir }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(self.state.parent().unwrap());
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", &self.state)
            .env("JOB_PROJECT_ROOTS", self.work.parent().unwrap())
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOBRS_TEST_UNIT_PREFIX", &self.prefix)
            .env("JOB_BY", "cli-test")
            .env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    /// `job run ...` with the usual flags; returns (output, id printed first).
    fn run(&mut self, extra: &[&str], cmd: &[&str]) -> (Output, String) {
        let mut a = vec!["run", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G"];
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

#[test]
fn run_wait_in_a_real_unit_then_show_logs_and_ls() {
    if common::skip_without_systemd("run_wait_in_a_real_unit_then_show_logs_and_ls") {
        return;
    }
    let mut fx = Fx::new("run_wait");
    let (o, id) = fx.run(&["--wait"], &["echo", "hello cli"]);
    let out = text(&o.stdout);
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with(&format!("{id}  [{PROJ}] ")) && lines[0].contains(" threads  log: "), "{out}");
    assert_eq!(lines[1], format!("{id} done exit=0"));
    let logs = text(&fx.job(&["logs", &id]).stdout);
    assert!(logs.contains("### $ echo 'hello cli'\nhello cli\n"), "{logs}");
    assert!(logs.contains(" done (exit 0) after "), "{logs}");
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["state"].as_str(), show["exit"].as_i64(), show["project"].as_str()), (Some("done"), Some(0), Some(PROJ)));
    assert!(show["cpu_sec"].is_number() && show["mem_peak"].is_number(), "{show}");
    let ls = text(&fx.job(&["ls", "-a"]).stdout);
    assert!(ls.lines().next().unwrap().starts_with("ID                PROJECT            BY                   STATE            TIME CORES    MEM THR GPU  WHY"), "{ls}");
    assert!(ls.contains(&format!("{id}  {PROJ:<18} cli-test             done ")), "{ls}");
    let row = text(&fx.job(&["ls", "--by", "cli-test"]).stdout);
    assert_eq!(row, format!("{id}  done      [{PROJ}] echo  cli test\n"));
}

/// What `not_moved` reads is on the record: a job that is only held, so no unit starts.
#[test]
fn here_timing_and_fetch_are_recorded_without_on() {
    let mut fx = Fx::new("here");
    let (o, id) = fx.run(&["--hold", "--here", "--timing", "--fetch", "r*.json"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["here"].as_bool(), show["timing"].as_bool()), (Some(true), Some(true)), "{show}");
    assert_eq!(show["fetch"], serde_json::json!(["r*.json"]));
}

/// The record of a job waiting for memory or the GPU: `ls` shows its line under it, in the table and in the short list.
#[test]
fn ls_shows_why_a_waiting_job_stays_here() {
    let mut fx = Fx::new("ls_stays");
    let (o, id) = fx.run(&["--hold"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let file = fx.state.join("jobs").join(format!("{id}.json"));
    let mut rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    // queued for the GPU; this test's own process stands for its runner
    for (k, v) in [("state", serde_json::json!("queued")), ("gpu", serde_json::json!(true)), ("unit_pid", serde_json::json!(std::process::id())), ("not_moved", serde_json::json!({"t": 1.0, "line": "stays here: no --fetch"}))] {
        rec[k] = v;
    }
    std::fs::write(&file, rec.to_string()).unwrap();
    for args in [&["ls"][..], &["ls", "--by", "cli-test"][..]] {
        let out = text(&fx.job(args).stdout);
        assert!(out.contains("stays here: no --fetch"), "{args:?}: {out}");
    }
    let json: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    assert_eq!(json[0]["not_moved"]["line"], "stays here: no --fetch", "{json}");
}

#[test]
fn a_failing_check_exits_with_its_code_and_says_why() {
    if common::skip_without_systemd("a_failing_check_exits_with_its_code_and_says_why") {
        return;
    }
    let mut fx = Fx::new("fail");
    let (o, id) = fx.run(&["--wait", "--check"], &["sh", "-c", "echo error: bad >&2; exit 3"]);
    assert_eq!(o.status.code(), Some(3));
    let out = text(&o.stdout);
    assert!(out.contains(&format!("{id} check-no exit=3\ncheck said no: error: bad\n")), "{out}");
    let ls = text(&fx.job(&["ls", "-a"]).stdout);
    assert!(ls.contains(" check said no "), "a check that said no reads so: {ls}");
    // exit 97 of the job itself is not the stall code
    let (o, _) = fx.run(&["--wait", "--check"], &["sh", "-c", "exit 97"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stdout).contains("the job itself failed with exit code 97"), "{}", text(&o.stdout));
}

#[test]
fn pause_resume_stop_and_the_other_session_rule() {
    if common::skip_without_systemd("pause_resume_stop_and_the_other_session_rule") {
        return;
    }
    let mut fx = Fx::new("pause");
    let o = fx
        .cmd(&["run", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G", "--", "sleep", "60"])
        .env("CLAUDE_CODE_SESSION_ID", "owner-session")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(id.clone());
    for _ in 0..60 {
        if text(&fx.job(&["ls"]).stdout).contains("running") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let p = text(&fx.job(&["pause", &id]).stdout);
    assert_eq!(p, format!("{id} paused (CPU released, memory kept; `job resume {id}` continues it)\n"));
    assert_eq!(text(&fx.job(&["resume", &id]).stdout), format!("{id} resumed\n"));
    // another Claude session may not stop it without --force
    let o = fx.cmd(&["stop", &id]).env("CLAUDE_CODE_SESSION_ID", "other-session").output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stderr), format!("job stop: {id} was started by another session (cli-test); add --force to stop it anyway\n"));
    let s = fx.job(&["stop", &id]);
    assert_eq!(text(&s.stdout), format!("stopping {id} [{PROJ}] sleep by cli-test\n{id} stopped\n"));
    let w = fx.job(&["wait", &id]);
    assert_eq!((w.status.code(), text(&w.stdout)), (Some(1), format!("{id} stopped exit=-15\n")));
}

#[test]
fn held_jobs_chain_repoint_start_again_and_cancel() {
    if common::skip_without_systemd("held_jobs_chain_repoint_start_again_and_cancel") {
        return;
    }
    let mut fx = Fx::new("held");
    let (o, a) = fx.run(&["--hold", "--out", "out.txt", "--disk", "1G"], &["echo", "first"]);
    assert_eq!(text(&o.stdout), format!("{a}  [{PROJ}] held  start it with: job start {a}\n"));
    let (o, b) = fx.run(&["--hold", "--out", "out.txt", "--disk", "1G", "--after", &a], &["echo", "second"]);
    assert_eq!(text(&o.stdout), format!("{b}  [{PROJ}] held  after {a}  start it with: job start {b}\n"));
    let r = text(&fx.job(&["repoint", &b, "--none"]).stdout);
    assert!(r.ends_with("now waits for nothing\n") && r.contains("waited for cli test"), "{r}");
    assert!(text(&fx.job(&["repoint", &b, "--after", &a]).stdout).contains(&format!("now waits for cli test ({a})")));
    let bad = fx.job(&["repoint", &b]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(text(&bad.stderr).starts_with("job repoint: give the runs to wait for"));
    assert_eq!(text(&fx.job(&["hold-ok", &a]).stdout), format!("{a} may start by itself when the PC is idle\n"));
    assert_eq!(text(&fx.job(&["needs-ok", &a]).stdout), format!("{a} needs your OK before it starts\n"));
    // starting b starts a first
    let s = text(&fx.job(&["start", &b]).stdout);
    assert_eq!(s, format!("started {b} and the 1 held job it waits for\n"));
    let w = fx.job(&["wait", &b]);
    assert_eq!((w.status.code(), text(&w.stdout)), (Some(0), format!("{b} done exit=0\n")));
    let again = text(&fx.job(&["again", &a]).stdout);
    let c = again.split_whitespace().next().unwrap().to_string();
    fx.ids.push(c.clone());
    assert_eq!(again, format!("{c}  held; start it with: job start {c}\n"));
    assert_eq!(text(&fx.job(&["stop", &c]).stdout), format!("{c} cancelled\n"));
    let rows: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    let last = rows.as_array().unwrap().last().unwrap();
    assert_eq!((last["id"].as_str(), last["state"].as_str(), last["again_of"].as_str()), (Some(c.as_str()), Some("cancelled"), Some(a.as_str())));
    // an unknown id
    let u = fx.job(&["stop", "9999-999999-ffff"]);
    assert_eq!((u.status.code(), text(&u.stderr)), (Some(1), "job: no job matches '9999-999999-ffff' (see `job ls -a`)\n".to_string()));
}

/// GitHub run 51856349462: `job start` said "Unit jobrs-test-1225-222134-5614.service was already loaded". Here a unit of that
/// form is made to exist first, as another state folder that drew the same id would have it.
#[test]
fn a_unit_of_another_state_folder_with_the_same_job_id_does_not_stop_a_start() {
    if common::skip_without_systemd("a_unit_of_another_state_folder_with_the_same_job_id_does_not_stop_a_start") {
        return;
    }
    let mut fx = Fx::new("samename");
    let (o, id) = fx.run(&["--hold", "--out", "out.txt", "--disk", "1G"], &["echo", "mine"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let other = format!("jobrs-test-{id}");
    let made = job::core::userbus::command("systemd-run")
        .args(["--user", "--collect", "--quiet", &format!("--unit={other}"), "--slice=jobrs-test.slice", "-p", "MemoryMax=64M", "sleep", "60"])
        .status()
        .unwrap();
    assert!(made.success());
    let s = fx.job(&["start", &id]);
    let w = fx.job(&["wait", &id]);
    let stopped = job::core::userbus::command("systemctl").args(["--user", "stop", &format!("{other}.service")]).status().unwrap();
    assert!(stopped.success());
    assert_eq!(text(&s.stdout), format!("started {id}\n"), "{}", text(&s.stderr));
    assert_eq!(text(&w.stdout), format!("{id} done exit=0\n"));
}

#[test]
fn a_memory_limit_without_a_unit_is_refused_and_no_job_is_made() {
    let mut fx = Fx::new("membare");
    let o = fx.job(&["run", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "4", "--", "true"]);
    // a job made by mistake is stopped with the others when the fixture is dropped
    fx.ids.extend(text(&o.stdout).split_whitespace().next().filter(|id| id.len() == 16).map(String::from));
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job run: --mem 4 is 4 bytes; write a unit, for example --mem 4G\n".to_string()), "{}", text(&o.stdout));
    assert_eq!(text(&fx.job(&["ls", "--json"]).stdout).trim(), "[]");
    // `job again` registers a held job from an ended record, which may hold a limit written before this check
    let jobs = fx.state.join("jobs");
    std::fs::create_dir_all(&jobs).unwrap();
    let old = "1226-000000-0000";
    let rec = format!(r#"{{"id":"{old}","state":"failed","name":"old","cmd":"true","cwd":{:?},"mem_limit":"4","submitted":1.0}}"#, fx.work);
    std::fs::write(jobs.join(format!("{old}.json")), rec).unwrap();
    let o = fx.job(&["again", old]);
    let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
    fx.ids.extend(text(&o.stdout).split_whitespace().next().filter(|id| id.len() == 16 && *id != old).map(String::from));
    assert!(!o.status.success() && said.contains("--mem 4 is 4 bytes; write a unit"), "{said}");
    let rows: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
}

#[test]
fn usage_errors_and_help() {
    let fx = Fx::new("usage");
    let o = fx.job(&["run", "--", "echo", "x"]);
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job run: --why \"what this run is for\" is required\n".to_string()));
    let o = fx.job(&["wait"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o.stderr).ends_with("job wait: error: the following arguments are required: id\n"));
    let o = fx.job(&["ls", "--since", "not-a-time"]);
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job ls: --since like 2h, 2026-12-05 or 2026-12-05T08:00, not 'not-a-time'\n".to_string()));
    let o = fx.job(&["zzz"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o.stderr).contains("argument sub: invalid choice: 'zzz'"));
    let o = fx.job(&["upstream"]); // a command not ported: no `python_cli` configured, so it fails naming the key
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("`upstream` is not built") && text(&o.stderr).contains("`python_cli` (JOB_PYTHON_CLI)"), "{}", text(&o.stderr));
    let o = fx.job(&["stop", "--help"]);
    assert!(o.status.success() && text(&o.stdout).starts_with("usage: job stop [-h] [--force] id\n"));
}

#[test]
fn json_status_and_prune() {
    if common::skip_without_systemd("json_status_and_prune") {
        return;
    }
    let mut fx = Fx::new("json");
    let (_, id) = fx.run(&["--wait"], &["true"]);
    let v: serde_json::Value = serde_json::from_slice(&fx.job(&["json"]).stdout).unwrap();
    assert!(v["machine"]["ncpu"].as_u64().unwrap() >= 1 && v["jobs"].as_array().unwrap().iter().any(|j| j["id"] == id.as_str()), "{v}");
    assert_eq!(v["bad_records"], 0);
    let top = text(&fx.job(&["top"]).stdout);
    assert!(top.starts_with("CPU ") && top.contains("PROJECT                  RUNNING QUEUED PAUSED  CORES     MEM UNMANAGED"), "{top}");
    assert_eq!(text(&fx.job(&["prune", "30"]).stdout), "pruned 0 jobs older than 30 days\n");
    assert_eq!(text(&fx.job(&["prune", "0"]).stdout), "pruned 1 jobs older than 0 days\n");
    assert!(!fx.state.join("jobs").join(format!("{id}.json")).exists());
}

// ---------------------------------------------------------------- review findings (no unit is started by these)

/// Write a record file the way Python would (`json.dumps(indent=1)`), into the scratch state.
fn put_record(fx: &Fx, id: &str, body: &str) {
    std::fs::create_dir_all(fx.state.join("jobs")).unwrap();
    std::fs::write(fx.state.join("jobs").join(format!("{id}.json")), format!("{{\n \"id\": \"{id}\",\n{body}\n}}")).unwrap();
}

#[test]
fn run_refuses_bad_threads_and_an_unreadable_eta() {
    if common::skip_without_systemd("run_refuses_bad_threads_and_an_unreadable_eta") {
        return;
    }
    let fx = Fx::new("bad_args");
    let held = ["run", "--hold", "--why", "cli test", "--step", "none", "--mem", "1G", "--out", "o.txt", "--disk", "1G"];
    let try_run = |extra: &[&str]| {
        let mut a = held.to_vec();
        a.extend_from_slice(extra);
        a.extend_from_slice(&["--", "true"]);
        fx.job(&a)
    };
    let o = try_run(&["--eta", "1m", "--threads", "-5"]);
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job run: --threads must be 1 or more (0 means the default), not -5\n".to_string()));
    let o = try_run(&["--eta", "1m", "--threads", "99999999999"]);
    assert_eq!(o.status.code(), Some(1));
    let o = try_run(&["--eta", "about 3h", "--threads", "2"]);
    assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), "job run: --eta like 40m, 1h45m or 1.5h, not 'about 3h'\n".to_string()));
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0, "a refused request writes no record");
    assert!(try_run(&["--eta", "1h30m", "--threads", "2"]).status.success());
}

#[test]
fn run_in_a_deleted_folder_fails_naming_the_cause() {
    let fx = Fx::new("gone_cwd");
    let c = fx.cmd(&["run", "--hold", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G", "--", "true"]);
    let mut sh = Command::new("sh");
    sh.arg("-c").arg(r#"mkdir gone && cd gone && rmdir ../gone && exec "$@""#).arg("sh").arg(c.get_program()).args(c.get_args()).current_dir(&fx.work);
    for (k, v) in c.get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let o = sh.output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("job run: cannot read the current directory:"), "{}", text(&o.stderr));
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0);
}

#[test]
fn a_relative_state_folder_is_recorded_as_an_absolute_path() {
    if common::skip_without_systemd("a_relative_state_folder_is_recorded_as_an_absolute_path") {
        return;
    }
    let fx = Fx::new("rel_state");
    let o = fx
        .cmd(&["run", "--hold", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G", "--", "true"])
        .env("JOBS_STATE", "relstate")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    let rec: serde_json::Value = serde_json::from_slice(&std::fs::read(fx.work.join("relstate/jobs").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(rec["log"].as_str(), Some(format!("{}/relstate/logs/{id}.log", fx.work.display()).as_str()));
}

#[test]
fn another_implementations_running_job_is_listed_not_marked_lost_and_a_damaged_progress_file_is_empty() {
    if common::skip_without_systemd("another_implementations_running_job_is_listed_not_marked_lost_and_a_damaged_progress_file_is_empty") {
        return;
    }
    // Python's record (no `unit_prefix`), older than the 15 s settle time, running with no `jobrs-test-` unit: the test build
    // must neither mark it lost (finding 2) nor fail on its damaged progress file (finding 1).
    let fx = Fx::new("foreign");
    let id = "1217-120500-ab01";
    let log = fx.state.join("logs").join(format!("{id}.log"));
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "### start\nPROGRESS 3/10 fitting\n").unwrap();
    put_record(&fx, id, &format!(
        " \"name\": \"py\",\n \"project\": \"p\",\n \"by\": \"py\",\n \"why\": \"started by python\",\n \"state\": \"running\",\n \"submitted\": 1.0,\n \"started\": 2.0,\n \"log\": \"{}\"",
        log.display()
    ));
    std::fs::create_dir_all(fx.state.join("progress")).unwrap();
    std::fs::write(fx.state.join("progress").join(format!("{id}.json")), "[[1.0, 0.1").unwrap();
    let o = fx.job(&["ls"]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{out}{err}");
    assert!(out.contains(id) && out.contains("running") && out.contains("[30% 3/10]"), "{out}");
    assert!(err.contains("damaged progress file") && err.contains(&format!("{id}.json")), "{err}");
    let rec: serde_json::Value = serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap();
    assert_eq!(rec["state"], "running", "{rec}");
    // stop refuses it, and leaves the record alone
    let s = fx.job(&["stop", "--force", id]);
    assert_eq!(s.status.code(), Some(1));
    assert!(text(&s.stderr).contains("another implementation"), "{}", text(&s.stderr));
    let rec: serde_json::Value = serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap();
    assert!(rec["state"] == "running" && rec.get("stopped_by").is_none(), "{rec}");
}

#[test]
fn a_record_with_nan_infinity_and_a_huge_integer_is_listed_and_kept() {
    if common::skip_without_systemd("a_record_with_nan_infinity_and_a_huge_integer_is_listed_and_kept") {
        return;
    }
    let fx = Fx::new("nan");
    let id = "1217-120501-ab02";
    put_record(&fx, id, " \"state\": \"done\",\n \"submitted\": 5.0,\n \"ended\": 6.0,\n \"cpu_sec\": NaN,\n \"x\": Infinity,\n \"huge\": 1180591620717411303424,\n \"why\": \"caf\\u00e9\"");
    let o = fx.job(&["ls", "-a"]);
    assert!(text(&o.stdout).contains(id), "{}{}", text(&o.stdout), text(&o.stderr));
    let j: serde_json::Value = serde_json::from_slice(&fx.job(&["json"]).stdout).unwrap();
    assert_eq!(j["bad_records"], 0);
    // a rewrite (hold-ok needs a held job; use again, which writes a new record, and prune, which reads this one)
    assert_eq!(text(&fx.job(&["prune", "0"]).stdout), "pruned 1 jobs older than 0 days\n");
}

#[test]
fn prune_leaves_a_log_outside_the_state_folder() {
    let fx = Fx::new("prune_outside");
    let id = "1217-120502-ab03";
    let outside = fx.work.join("python-state-log.log");
    std::fs::write(&outside, "keep me").unwrap();
    put_record(&fx, id, &format!(" \"state\": \"done\",\n \"submitted\": 5.0,\n \"ended\": 6.0,\n \"log\": \"{}\"", outside.display()));
    let o = fx.job(&["prune", "0"]);
    assert_eq!(text(&o.stdout), "pruned 1 jobs older than 0 days\n");
    assert!(text(&o.stderr).contains("is outside"), "{}", text(&o.stderr));
    assert!(outside.exists(), "a file outside the state folder is never deleted");
    assert!(!fx.state.join("jobs").join(format!("{id}.json")).exists());
}

// Linux only: the test runs GNU `timeout`, which macOS does not have
#[cfg(target_os = "linux")]
#[test]
fn logs_follow_stops_when_the_reader_goes_away() {
    // Review finding: `job logs -f ID | head -2` hung until the job ended.
    let fx = Fx::new("logs_pipe");
    let id = "1217-120503-ab04";
    let log = fx.work.join("grow.log");
    std::fs::write(&log, "one\ntwo\nthree\n").unwrap();
    put_record(&fx, id, &format!(" \"state\": \"running\",\n \"submitted\": 1.0,\n \"started\": 2.0,\n \"log\": \"{}\"", log.display()));
    let mut grow = Command::new("sh").arg("-c").arg(format!("for i in $(seq 1 60); do echo more >> '{}'; sleep 0.25; done", log.display())).spawn().unwrap();
    let c = fx.cmd(&["logs", "-f", id, "-n", "3"]);
    let t0 = std::time::Instant::now();
    let mut sh = Command::new("bash");
    sh.arg("-c").arg(r#"timeout 12 "$@" | head -2 > /dev/null; echo ${PIPESTATUS[0]}"#).arg("bash").arg(c.get_program()).args(c.get_args()).current_dir(&fx.work);
    for (k, v) in c.get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let o = sh.output().unwrap();
    let _ = grow.kill();
    let _ = grow.wait();
    let rc = text(&o.stdout);
    assert_eq!(rc.trim(), "0", "the command ends by itself, not by the 12 s timeout (124): {rc} {}", text(&o.stderr));
    assert!(t0.elapsed().as_secs() < 11, "{:?}", t0.elapsed());
}

#[test]
fn a_damaged_auto_held_file_is_an_error_and_a_missing_one_is_off() {
    let fx = Fx::new("autoheld-damaged");
    let ok = fx.job(&["auto-held", "off"]);
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok.stderr));
    std::fs::remove_file(fx.state.join("auto_held.json")).unwrap();
    let missing = fx.cmd(&["auto-held"]).env("JOB_PORT", "9").output().unwrap();
    assert_eq!(missing.status.code(), Some(0), "{}", text(&missing.stderr));
    assert!(text(&missing.stdout).starts_with("run held jobs when the PC is idle for an hour: off"), "{}", text(&missing.stdout));
    for damaged in ["{\"on\": tr", "[1, 2]", ""] {
        std::fs::write(fx.state.join("auto_held.json"), damaged).unwrap();
        let o = fx.cmd(&["auto-held"]).env("JOB_PORT", "9").output().unwrap();
        assert_eq!(o.status.code(), Some(1), "damaged file {damaged:?} was read as a switch: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains("auto_held.json"), "{}", text(&o.stderr));
    }
}

/// The commands the Rust tool has not ported (args.rs `NOT_BUILT`) run in the Python CLI named by `python_cli`, as an explicit, counted
/// fallback; the stand-in here prints what it got and exits 3, so the arguments, the state folder and the exit code are all seen.
#[test]
fn an_unported_command_runs_in_the_configured_python_cli_with_a_logged_fallback() {
    let fx = Fx::new("pycli");
    let stand_in = fx.work.join("pycli.sh");
    job::core::exe::write_exe(&stand_in, "#!/bin/sh\necho \"args: $*\"\necho \"state: $JOBS_STATE\"\nexit 3\n", 0o755).unwrap();
    for cmd in ["connector", "upstream", "approval", "workflows", "plan", "page", "nudge", "watchdog", "backup"] {
        let mut c = fx.cmd(&[cmd, "news", "--mark"]);
        // a command line: the program, then its own leading arguments
        c.env("JOB_PYTHON_CLI", format!("{} lead", stand_in.display()));
        let o = c.output().unwrap();
        assert_eq!(o.status.code(), Some(3), "{cmd}: the exit code of the Python CLI is the command's");
        assert_eq!(text(&o.stdout), format!("args: lead {cmd} news --mark\nstate: {}\n", fx.state.display()), "{cmd}");
        let err = text(&o.stderr);
        assert_eq!(err.lines().count(), 1, "{cmd}: one line on stderr: {err}");
        assert!(err.starts_with("job: fallback #1 (python CLI):") && err.contains(&format!("`job {cmd}` is not built")) && err.contains("config key python_cli"), "{cmd}: {err}");
    }
    // a key that names a program that is not there fails naming the key, and an empty key too
    let mut c = fx.cmd(&["upstream", "news"]);
    c.env("JOB_PYTHON_CLI", "/nonexistent/python-cli");
    let o = c.output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("cannot run the Python CLI `/nonexistent/python-cli` (config key python_cli)"), "{}", text(&o.stderr));
}

#[test]
fn a_scoring_run_is_recorded_listed_and_kept_by_again() {
    if common::skip_without_systemd("a_scoring_run_is_recorded_listed_and_kept_by_again") {
        return;
    }
    let mut fx = Fx::new("score");
    // under the temp folder, not target/: a machine's sealed_rule would hide a folder of this name from later jobs
    let data = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("cli").join(format!("score-{}", std::process::id())).join(format!("data_{}", "sealed"));
    std::fs::create_dir_all(&data).unwrap();
    let (o, s) = fx.run(&["--hold", "--score", "--sealed", &data.display().to_string()], &["echo", "scored"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let (_, p) = fx.run(&["--hold"], &["echo", "plain"]);
    let show = |id: &str| -> serde_json::Value { serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap() };
    assert_eq!(show(&s).get("score"), Some(&serde_json::Value::Bool(true)));
    assert_eq!(show(&p).get("score"), None);
    // the table (`ls -a`) and the short rows (`ls --by`) both mark the scoring run, and only it
    for args in [&["ls", "-a"][..], &["ls", "--by", "cli-test"][..]] {
        let out = text(&fx.job(args).stdout);
        let line = |id: &str| out.lines().find(|l| l.starts_with(id)).unwrap_or_else(|| panic!("{args:?}: no {id} in {out}")).to_string();
        assert!(line(&s).contains("[scoring] "), "{args:?}: {out}");
        assert!(!line(&p).contains("scoring"), "{args:?}: {out}");
    }
    let rows: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    let row = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(row(&s).get("score"), Some(&serde_json::Value::Bool(true)));
    assert_eq!(row(&p).get("score"), None);
    // `job again` keeps the flag
    fx.job(&["stop", &s]);
    let again = text(&fx.job(&["again", &s]).stdout);
    let c = again.split_whitespace().next().unwrap().to_string();
    fx.ids.push(c.clone());
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &c]).stdout).unwrap();
    assert_eq!(show.get("score"), Some(&serde_json::Value::Bool(true)), "{again}");
    let help = text(&fx.job(&["run", "--help"]).stdout);
    assert!(help.contains("  --score            this run scores against held-out truth: it alone may read the project's sealed\n"), "{help}");
}

// ---------------------------------------------------------------- the tree step a run serves, and its --eta

/// A tree with a live root, a live step and a dead step, written by hand (the rules of `plan/tree.jsonl`).
const TREE: &str = concat!(
    r#"{"id":"root","parent":null,"state":"open","short":"Does it work?","title":"Root","result":"Not yet"}"#,
    "\n",
    r#"{"id":"edge-fix","parent":"root","state":"open","short":"Can we fix the edge error?","title":"Edge","result":"Not yet"}"#,
    "\n",
    r#"{"id":"old-way","parent":"root","state":"dead","short":"Does the old way work?","title":"Old","result":"No"}"#,
    "\n",
);

/// A held `job run` with everything but `--step` and `--eta`, which `extra` gives.
fn hold_with(fx: &mut Fx, extra: &[&str]) -> (Output, String) {
    let mut a = vec!["run", "--hold", "--why", "cli test", "--mem", "1G", "--out", "o.txt", "--disk", "1G"];
    a.extend_from_slice(extra);
    a.extend_from_slice(&["--", "true"]);
    let o = fx.job(&a);
    let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
    if id.len() == 16 {
        fx.ids.push(id.clone());
    }
    (o, id)
}

fn write_tree(dir: &std::path::Path, body: &str) {
    std::fs::create_dir_all(dir.join("plan")).unwrap();
    std::fs::write(dir.join("plan/tree.jsonl"), body).unwrap();
}

fn no_record(fx: &Fx) -> bool {
    !fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0
}

fn refused(o: &Output) -> String {
    assert_eq!(o.status.code(), Some(1), "accepted: {}{}", text(&o.stdout), text(&o.stderr));
    text(&o.stderr)
}

#[test]
fn gpu_auto_ok_and_hold_ok_are_for_this_pcs_gpu_only() {
    if common::skip_without_systemd("gpu_auto_ok_and_hold_ok_are_for_this_pcs_gpu_only") {
        return;
    }
    let mut fx = Fx::new("gpuauto");
    let (o, a) = fx.run(&["--hold", "--out", "o.txt", "--disk", "1G", "--gpu", "--auto-ok"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(record(&fx, &a)["needs_ok"], false);
    assert_eq!(text(&fx.job(&["needs-ok", &a]).stdout), format!("{a} needs your OK before it starts\n"));
    assert_eq!(text(&fx.job(&["hold-ok", &a]).stdout), format!("{a} may start by itself when the PC is idle\n"));
    assert_eq!(record(&fx, &a)["needs_ok"], false);
    // chained after another run, it says when it will start
    let (o, b) = fx.run(&["--hold", "--out", "o.txt", "--disk", "1G", "--gpu", "--auto-ok", "--after", &a], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!((&record(&fx, &b)["needs_ok"], &record(&fx, &b)["after"]), (&serde_json::json!(false), &serde_json::json!([a])));
    assert_eq!(text(&fx.job(&["hold-ok", &b]).stdout), format!("{b} may start by itself when the run it waits for is done\n"));
    // the same job on a shared machine: hold-ok is refused, saying why
    let file = fx.state.join("jobs").join(format!("{a}.json"));
    let mut r: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    r["on"] = serde_json::json!("cluster");
    r["needs_ok"] = serde_json::json!(true);
    std::fs::write(&file, r.to_string()).unwrap();
    let o = fx.job(&["hold-ok", &a]);
    assert_eq!((o.status.code(), text(&o.stdout)), (Some(1), format!("{a} uses a shared machine's GPU: a GPU run on a shared machine starts only with your OK\n")));
    // and registering one is refused before any machine is asked
    let (o, _) = fx.run(&["--hold", "--out", "o.txt", "--disk", "1G", "--gpu", "--auto-ok", "--on", "cluster"], &["true"]);
    assert!(refused(&o).contains("a GPU run on a shared machine starts only with your OK"), "{}", text(&o.stderr));
}

#[test]
fn run_without_step_or_eta_is_refused_naming_the_fix() {
    let mut fx = Fx::new("noflags");
    let (o, _) = hold_with(&mut fx, &["--eta", "1m"]);
    assert_eq!(refused(&o), "job run: --step ID is required: the id of the step in this project's plan/tree.jsonl this run serves (job step list), or --step none\n");
    let (o, _) = hold_with(&mut fx, &["--step", "none"]);
    assert_eq!(refused(&o), "job run: --eta is required, like 40m or 1h30m\n");
    assert!(no_record(&fx), "a refused request writes no record");
}

#[test]
fn run_stores_the_step_and_its_short_label_found_from_the_cwd_upwards() {
    if common::skip_without_systemd("run_stores_the_step_and_its_short_label_found_from_the_cwd_upwards") {
        return;
    }
    let mut fx = Fx::new("step_ok");
    write_tree(&fx.work, TREE);
    let sub = fx.work.join("a/b");
    std::fs::create_dir_all(&sub).unwrap();
    let (o, id) = hold_with(&mut fx, &["--eta", "1m", "--step", "edge-fix", "--cwd", sub.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["step"].as_str(), show["step_short"].as_str()), (Some("edge-fix"), Some("Can we fix the edge error?")), "{show}");
    let ls: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    assert_eq!((ls[0]["step"].as_str(), ls[0]["step_short"].as_str()), (Some("edge-fix"), Some("Can we fix the edge error?")), "{ls}");
    let all: serde_json::Value = serde_json::from_slice(&fx.job(&["json"]).stdout).unwrap();
    assert_eq!(all["jobs"][0]["step_short"].as_str(), Some("Can we fix the edge error?"), "{all}");
    // the label is copied: a later edit of the tree does not change the record, and `job again` keeps both
    write_tree(&fx.work, &TREE.replace("Can we fix the edge error?", "Renamed?"));
    assert!(fx.job(&["stop", &id]).status.success());
    let again = fx.job(&["again", &id]);
    let new = text(&again.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(new.clone());
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &new]).stdout).unwrap();
    assert_eq!((show["step"].as_str(), show["step_short"].as_str()), (Some("edge-fix"), Some("Can we fix the edge error?")), "{show}");
}

#[test]
fn an_unknown_or_dead_step_is_refused_and_none_is_stored() {
    if common::skip_without_systemd("an_unknown_or_dead_step_is_refused_and_none_is_stored") {
        return;
    }
    let mut fx = Fx::new("step_bad");
    write_tree(&fx.work, TREE);
    let (o, _) = hold_with(&mut fx, &["--eta", "1m", "--step", "edge-fx"]);
    let err = refused(&o);
    // the nearest id comes first
    assert!(err.starts_with("job run: no step \"edge-fx\" in ") && err.contains("closest: edge-fix, ") && err.ends_with("(job step list shows all), or --step none\n"), "{err}");
    let (o, _) = hold_with(&mut fx, &["--eta", "1m", "--step", "old-way"]);
    assert_eq!(refused(&o), "job run: step old-way is dead; name a live step or none\n");
    assert!(no_record(&fx), "a refused request writes no record");
    let (o, id) = hold_with(&mut fx, &["--eta", "1m", "--step", "none"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!((show["step"].as_str(), show.get("step_short")), (Some("none"), None), "{show}");
}

#[test]
fn unknown_step_suggestions_are_at_most_five() {
    let mut fx = Fx::new("step_five");
    let mut tree = TREE.to_string();
    for i in 0..8 {
        tree += &format!("{{\"id\":\"s{i}\",\"parent\":\"root\",\"state\":\"open\",\"short\":\"Q{i}?\",\"title\":\"T\",\"result\":\"R\"}}\n");
    }
    write_tree(&fx.work, &tree);
    let (o, _) = hold_with(&mut fx, &["--eta", "1m", "--step", "s9"]);
    let err = refused(&o);
    let list = err.split("closest: ").nth(1).unwrap().split(" (job step list").next().unwrap();
    assert_eq!(list.split(", ").count(), 5, "{err}");
}

#[test]
fn where_no_folder_above_has_a_tree_only_none_works() {
    if common::skip_without_systemd("where_no_folder_above_has_a_tree_only_none_works") {
        return;
    }
    // outside the checkout: the folders above the fixtures may hold this project's own tree
    let bare = std::env::temp_dir().join(format!("jobrs-notree-{}", std::process::id()));
    std::fs::create_dir_all(&bare).unwrap();
    assert!(bare.ancestors().all(|d| !d.join("plan/tree.jsonl").exists()), "{} lies below a tree", bare.display());
    let mut fx = Fx::new("no_tree");
    let cwd = bare.to_str().unwrap();
    let (o, _) = hold_with(&mut fx, &["--eta", "1m", "--step", "edge-fix", "--cwd", cwd]);
    let err = refused(&o);
    assert!(err.starts_with("job run: no plan/tree.jsonl in ") && err.ends_with(" or any folder above it, so only --step none works here\n"), "{err}");
    let (o, _) = hold_with(&mut fx, &["--eta", "1m", "--step", "none", "--cwd", cwd]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    std::fs::remove_dir_all(&bare).unwrap();
}

#[test]
fn a_record_from_before_steps_still_shows_lists_and_runs_again() {
    if common::skip_without_systemd("a_record_from_before_steps_still_shows_lists_and_runs_again") {
        return;
    }
    let mut fx = Fx::new("old_record");
    let id = "0101-000000-aaaa";
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    put_record(&fx, id, &format!(" \"state\": \"done\",\n \"cmd\": \"true\",\n \"why\": \"old\",\n \"cwd\": \"{}\",\n \"submitted\": {now},\n \"ended\": {now}", fx.work.display()));
    let show = fx.job(&["show", id]);
    assert!(show.status.success(), "{}", text(&show.stderr));
    let ls: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    assert_eq!((ls[0]["id"].as_str(), ls[0].get("step")), (Some(id), None), "{ls}");
    let again = fx.job(&["again", id]);
    assert!(again.status.success(), "{}", text(&again.stderr));
    let new = text(&again.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(new.clone());
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &new]).stdout).unwrap();
    assert_eq!((show["why"].as_str(), show.get("step")), (Some("old"), None), "{show}");
}

#[test]
fn a_git_worktree_with_no_tree_uses_the_tree_of_its_main_checkout() {
    if common::skip_without_systemd("a_git_worktree_with_no_tree_uses_the_tree_of_its_main_checkout") {
        return;
    }
    // outside this checkout, whose own tree would otherwise be found first
    let top = std::env::temp_dir().join(format!("jobrs-worktree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&top);
    std::fs::create_dir_all(top.join("main")).unwrap();
    assert!(top.ancestors().all(|d| !d.join("plan/tree.jsonl").exists()), "{} lies below a tree", top.display());
    let (main, wt) = (top.join("main"), top.join("wt"));
    let git = |args: &[&str]| {
        let mut c = Command::new("git");
        for (k, _) in std::env::vars() {
            if k.starts_with("GIT_") {
                c.env_remove(k);
            }
        }
        let o = c.arg("-C").arg(&main).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "start"]);
    git(&["worktree", "add", "-q", wt.to_str().unwrap()]);
    let sub = wt.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    let mut fx = Fx::new("worktree");
    let args = ["--eta", "1m", "--step", "edge-fix", "--cwd", sub.to_str().unwrap()];
    // neither the worktree nor the main checkout has a tree yet
    let (o, _) = hold_with(&mut fx, &args);
    assert!(refused(&o).contains("so only --step none works here"), "{}", text(&o.stderr));
    write_tree(&main, TREE); // not committed, as an ignored plan/ is
    let (o, id) = hold_with(&mut fx, &args);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["step_short"].as_str(), Some("Can we fix the edge error?"), "{show}");
    // the run stays in the worktree
    assert_eq!(show["cwd"].as_str(), std::fs::canonicalize(&sub).unwrap().to_str(), "{show}");
    std::fs::remove_dir_all(&top).unwrap();
}

// ---------------------------------------------------------------- `job run` from inside a job

/// The record of a parent job in `state`, with `extra` keys (each `"key": value,`).
fn put_parent(fx: &Fx, id: &str, state: &str, extra: &str) {
    put_record(fx, id, &format!(" \"state\": \"{state}\",\n {extra}\n \"cmd\": \"sh\",\n \"submitted\": 1.0"));
}

/// A held `job run` with neither `--step` nor `--eta`, as a script of a job with id `job_id` makes it.
fn nested(fx: &mut Fx, job_id: &str, extra: &[&str]) -> (Output, String) {
    let mut a = vec!["run", "--hold", "--why", "nested", "--mem", "1G", "--out", "o.txt", "--disk", "1G"];
    a.extend_from_slice(extra);
    a.extend_from_slice(&["--", "true"]);
    let o = fx.cmd(&a).env("JOB_ID", job_id).output().unwrap();
    let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
    if id.len() == 16 {
        fx.ids.push(id.clone());
    }
    (o, id)
}

fn record(fx: &Fx, id: &str) -> serde_json::Value {
    serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap()
}

#[test]
fn a_run_started_by_a_real_job_takes_its_step_and_needs_no_eta() {
    if common::skip_without_systemd("a_run_started_by_a_real_job_takes_its_step_and_needs_no_eta") {
        return;
    }
    let mut fx = Fx::new("nested_real");
    write_tree(&fx.work, TREE);
    let script = format!("{} run --hold --why nested --mem 1G --out o.txt --disk 1G -- true", common::job_path());
    let (o, parent) = fx.run(&["--wait", "--step", "edge-fix"], &["sh", "-c", &script]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let log = text(&fx.job(&["logs", &parent]).stdout);
    assert!(log.contains(&format!("job run: --step and --eta taken from job {parent}\n")), "{log}");
    let child = log.lines().find(|l| l.contains("] held")).and_then(|l| l.split_whitespace().next()).expect(&log).to_string();
    fx.ids.push(child.clone());
    let r = record(&fx, &child);
    assert_eq!((r["step"].as_str(), r["step_short"].as_str()), (Some("edge-fix"), Some("Can we fix the edge error?")), "{r}");
    assert_eq!(r["step_from"].as_str(), Some(format!("parent {parent}").as_str()), "{r}");
    assert!(r["eta"].is_null(), "{r}");
}

#[test]
fn only_a_live_parent_job_lets_step_and_eta_be_left_out() {
    if common::skip_without_systemd("only_a_live_parent_job_lets_step_and_eta_be_left_out") {
        return;
    }
    let mut fx = Fx::new("nested_rules");
    write_tree(&fx.work, TREE);
    let (live, ended, old) = ("0101-000000-aaaa", "0101-000000-bbbb", "0101-000000-cccc");
    put_parent(&fx, live, "running", "\"step\": \"edge-fix\", \"step_short\": \"Can we fix the edge error?\",");
    put_parent(&fx, ended, "done", "\"step\": \"edge-fix\",");
    put_parent(&fx, old, "running", "");
    // refused: the parent ended, the record is missing, or JOB_ID is some other scheduler's
    let (o, _) = nested(&mut fx, ended, &[]);
    assert!(refused(&o).starts_with("job run: --step ID is required") && text(&o.stderr).contains(&format!("job {ended} has ended")), "{}", text(&o.stderr));
    let (o, _) = nested(&mut fx, "0101-000000-dddd", &[]);
    assert!(refused(&o).contains("0101-000000-dddd, which has no record"), "{}", text(&o.stderr));
    let (o, _) = nested(&mut fx, "4711", &[]);
    assert_eq!(refused(&o), "job run: --step ID is required: the id of the step in this project's plan/tree.jsonl this run serves (job step list), or --step none\n");
    // an explicit --step is still checked, and is not the parent's
    let (o, _) = nested(&mut fx, live, &["--step", "old-way"]);
    assert_eq!(refused(&o), "job run: step old-way is dead; name a live step or none\n");
    let (o, id) = nested(&mut fx, live, &["--step", "root"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let r = record(&fx, &id);
    assert_eq!((r["step"].as_str(), r.get("step_from")), (Some("root"), None), "{r}");
    // a parent registered before steps: the run serves none
    let (o, id) = nested(&mut fx, old, &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let r = record(&fx, &id);
    assert_eq!((r["step"].as_str(), r["step_from"].as_str()), (Some("none"), Some("parent 0101-000000-cccc")), "{r}");
    // a run that may start by itself still says how long it takes
    let (o, _) = nested(&mut fx, live, &["--auto-ok"]);
    assert!(refused(&o).contains("--auto-ok needs an --eta"), "{}", text(&o.stderr));
}

#[test]
fn a_job_in_a_git_worktree_belongs_to_the_main_checkouts_project() {
    if common::skip_without_systemd("a_job_in_a_git_worktree_belongs_to_the_main_checkouts_project") {
        return;
    }
    let mut fx = Fx::new("worktree_project");
    let code = fx.work.parent().unwrap().to_path_buf();
    let (main, tree) = (code.join("walnut"), code.join(".worktrees/walnut/w1"));
    std::fs::create_dir_all(&main).unwrap();
    let git = |args: &[&str]| {
        let o = Command::new("git").arg("-C").arg(&main).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).env_remove("GIT_DIR").env_remove("GIT_COMMON_DIR").output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    git(&["worktree", "add", "-q", tree.to_str().unwrap()]);
    let sub = tree.join("runs");
    std::fs::create_dir_all(&sub).unwrap();
    let (o, id) = hold_with(&mut fx, &["--eta", "1m", "--step", "none", "--cwd", sub.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["project"], "walnut", "{show}");
    // a script of the worktree, run from another project's folder: the script's project, under its main name
    let script = tree.join("fit.sh");
    std::fs::write(&script, "true\n").unwrap();
    let o = fx.job(&["run", "--hold", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "1G", "--", "bash", script.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(id.clone());
    let show: serde_json::Value = serde_json::from_slice(&fx.job(&["show", &id]).stdout).unwrap();
    assert_eq!(show["project"], "walnut", "{show}");
}

/// Python that writes `bytes` to the file `name` in the working folder and waits for the disk (fsync), then sleeps.
fn writer(name: &str, bytes: u64, then_sleep: u64) -> String {
    format!("import os,time\nf=open('{name}','wb')\nf.write(bytes({bytes}))\nf.flush()\nos.fsync(f.fileno())\ntime.sleep({then_sleep})")
}

fn shown(fx: &Fx, id: &str) -> serde_json::Value {
    serde_json::from_slice(&fx.job(&["show", id]).stdout).unwrap()
}

/// The expected number is what the job itself writes: 50 MB, plus at most 30 MB of the shell's, log's and runner's own.
fn written_between(fx: &Fx, id: &str, low: u64, high: u64) {
    let show = shown(fx, id);
    let w = show["written_bytes"].as_u64().unwrap_or_else(|| panic!("no written_bytes: {show}"));
    assert!((low..high).contains(&w), "written {w}: {show}");
    assert!(show["read_bytes"].is_u64(), "{show}");
    let text = show["disk_io"].as_str().unwrap_or_else(|| panic!("no disk_io: {show}"));
    assert!(text.starts_with("written "), "{text}");
    let source = show["io_source"].as_str().unwrap();
    assert!(["cgroup", "process_tree"].contains(&source), "{show}");
    assert_eq!(source == "process_tree", text.contains("process tree") && show["io_misses"].as_str().is_some_and(|m| m.contains("detach")), "{show}");
}

#[test]
fn a_job_records_the_bytes_it_wrote() {
    if common::skip_without_systemd("a_job_records_the_bytes_it_wrote") {
        return;
    }
    let mut fx = Fx::new("io_one");
    let (o, id) = fx.run(&["--wait"], &["python3", "-c", &writer("big", 50_000_000, 0)]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    written_between(&fx, &id, 50_000_000, 80_000_000);
}

#[test]
fn short_lived_processes_are_counted_and_nothing_twice() {
    if common::skip_without_systemd("short_lived_processes_are_counted_and_nothing_twice") {
        return;
    }
    let mut fx = Fx::new("io_short");
    let one = writer("part$i", 2_000_000, 0);
    let script = format!("i=0; while [ $i -lt 25 ]; do i=$((i+1)); python3 -c \"{one}\" || exit 1; done");
    let (o, id) = fx.run(&["--wait"], &["sh", "-c", &script]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    written_between(&fx, &id, 50_000_000, 80_000_000);
}

#[test]
fn a_detached_process_is_counted_as_far_as_it_was_sampled_and_a_running_job_shows_it() {
    if common::skip_without_systemd("a_detached_process_is_counted_as_far_as_it_was_sampled_and_a_running_job_shows_it") {
        return;
    }
    let mut fx = Fx::new("io_orphan");
    // the subshell ends at once, so the writer leaves the job's process tree; it lives 4 s more, then the command goes on
    let script = format!("(python3 -c \"{}\" &); sleep 30", writer("big", 20_000_000, 4));
    let (o, id) = fx.run(&[], &["sh", "-c", &script]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    // while it runs (past the writer's end, before the next command ends) the record and `job top` hold the figure
    std::thread::sleep(std::time::Duration::from_secs(12));
    let show = shown(&fx, &id);
    assert_eq!(show["state"], "running", "{show}");
    assert!(show["written_bytes"].as_u64().is_some_and(|w| (20_000_000..40_000_000).contains(&w)), "{show}");
    let top = text(&fx.job(&["top"]).stdout);
    assert!(top.contains("WRITTEN") && top.lines().any(|l| l.starts_with(&id) && l.contains("M tree")), "{top}");
    let status: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    assert!(status.to_string().contains("\"written_bytes\":"), "{status}");
}

/// The unit's `MemoryMax` as systemd reports it.
fn memory_max(prefix: &str, id: &str) -> String {
    let o = job::core::userbus::command("systemctl").args(["--user", "show", "-p", "MemoryMax", "--value", &format!("{prefix}{id}.service")]).output().expect("systemctl runs");
    text(&o.stdout).trim().to_string()
}

#[test]
fn mem_changes_the_cap_of_a_live_unit_and_show_reports_it() {
    if common::skip_without_systemd("mem_changes_the_cap_of_a_live_unit_and_show_reports_it") {
        return;
    }
    let mut fx = Fx::new("mem");
    let (o, id) = fx.run(&["--mem", "100M"], &["sleep", "60"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let t = std::time::Instant::now();
    while !text(&fx.job(&["show", &id]).stdout).contains("\"state\": \"running\"") {
        assert!(t.elapsed() < std::time::Duration::from_secs(60), "{}", text(&fx.job(&["show", &id]).stdout));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // 200 * 2^20 and 220 * 2^20, by hand
    for (size, bytes, pause) in [("200M", "209715200", false), ("220M", "230686720", true)] {
        if pause {
            assert!(fx.job(&["pause", &id]).status.success());
        }
        let m = fx.job(&["mem", &id, size, "--by", "cli-test"]);
        assert!(m.status.success(), "{}{}", text(&m.stdout), text(&m.stderr));
        assert_eq!(memory_max(&fx.prefix, &id), bytes);
        let show = text(&fx.job(&["show", &id]).stdout);
        assert!(show.contains(&format!("\"mem_limit\": \"{size}\"")), "{show}");
    }
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains("memory cap 100M -> 200M by cli-test") && log.contains("memory cap 200M -> 220M by cli-test"), "{log}");
    fx.job(&["resume", &id]);
    fx.job(&["stop", &id]);
    let ended = fx.job(&["mem", &id, "230M"]);
    assert_eq!(ended.status.code(), Some(1));
    assert!(text(&ended.stderr).contains("is stopped, not running or paused"), "{}", text(&ended.stderr));
}

#[test]
fn mem_on_another_sessions_job_needs_force_and_the_log_names_who() {
    if common::skip_without_systemd("mem_on_another_sessions_job_needs_force_and_the_log_names_who") {
        return;
    }
    let mut fx = Fx::new("mem-other");
    let o = fx.cmd(&["run", "--why", "cli test", "--step", "none", "--eta", "1m", "--mem", "100M", "--", "sleep", "60"]).env("CLAUDE_CODE_SESSION_ID", "owner-session").output().unwrap();
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let id = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(id.clone());
    let t = std::time::Instant::now();
    while !text(&fx.job(&["show", &id]).stdout).contains("\"state\": \"running\"") {
        assert!(t.elapsed() < std::time::Duration::from_secs(60), "{}", text(&fx.job(&["show", &id]).stdout));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let mem = |args: &[&str], session: &str, by: &str| fx.cmd(args).env("CLAUDE_CODE_SESSION_ID", session).env("JOB_BY", by).output().unwrap();
    let before = memory_max(&fx.prefix, &id);
    // `--force-mem` is about memory, not about whose job it is
    for args in [&["mem", &id, "200M"][..], &["mem", &id, "200M", "--force-mem"]] {
        let o = mem(args, "other-session", "intruder");
        assert_eq!((o.status.code(), text(&o.stderr)), (Some(1), format!("job mem: {id} was started by another session (cli-test); add --force to mem it anyway\n")));
    }
    assert_eq!(memory_max(&fx.prefix, &id), before);
    let o = mem(&["mem", &id, "200M", "--force"], "other-session", "intruder");
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = mem(&["mem", &id, "220M"], "owner-session", "cli-test");
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains("memory cap 100M -> 200M by intruder") && log.contains("memory cap 200M -> 220M by cli-test"), "{log}");
}
