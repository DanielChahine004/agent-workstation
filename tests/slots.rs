//! `job run --slot NAME` end to end, on the `Posix` back-end (scratch state, `JOBRS_TEST_UNITS=1`, no systemd unit made).
//! Expected values are the spec's: N jobs hold the N slots, the next waits in the job system and reserves nothing, slots go
//! first come first served, and a slot is free once its job ended in any state or its processes are gone.

mod common;

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Fx {
    state: PathBuf,
    work: PathBuf,
    ids: Vec<String>,
    _dir: common::Tmp,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Fx {
    /// `slots`: the config's text after `mem_cap`.
    fn new(name: &str, slots: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("slots/{name}-{}-{n}", std::process::id()));
        let (state, work) = (dir.join("state"), dir.join("work"));
        for d in [&state, &work] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(dir.join("config.toml"), format!("mem_cap = \"12G\"\n{slots}")).unwrap();
        Fx { state, work, ids: vec![], _dir: dir }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(self.state.parent().unwrap());
        c.args(args)
            .current_dir(&self.work)
            .env("JOBS_STATE", &self.state)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BACKEND", "posix")
            .env("JOB_BY", "slots-test")
            .env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    fn submit(&mut self, why: &str, extra: &[&str], script: &str) -> (Output, String) {
        let mut a = vec!["run", "--why", why, "--step", "none", "--eta", "1m", "--mem", "64M"];
        a.extend_from_slice(extra);
        a.extend_from_slice(&["--", "bash", "-c", script]);
        let o = self.job(&a);
        let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
        if id.len() == 16 {
            self.ids.push(id.clone());
        }
        (o, id)
    }

    /// A job holding (or queued for) the build slot; its command prints its slot and runs until `<tag>.go` is there.
    fn build(&mut self, tag: &str) -> String {
        let go = self.work.join(format!("{tag}.go"));
        let script = format!("echo SLOT=$JOB_SLOT_BUILD PATH_=$JOB_SLOT_BUILD_PATH; while [ ! -e '{}' ]; do sleep 0.05; done", go.display());
        let (o, id) = self.submit(&format!("build {tag}"), &["--slot", "build"], &script);
        assert!(o.status.success() && id.len() == 16, "{}{}", text(&o.stdout), text(&o.stderr));
        id
    }

    fn end(&self, tag: &str) {
        std::fs::write(self.work.join(format!("{tag}.go")), "").unwrap();
    }

    fn rec(&self, id: &str) -> Value {
        let p = self.state.join("jobs").join(format!("{id}.json"));
        serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap()
    }

    fn wait(&self, id: &str, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let t = Instant::now();
        loop {
            let r = self.rec(id);
            if f(&r) {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(60), "{id}: timed out waiting for {what}: {r}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Running, and its first line printed.
    fn started(&self, id: &str) -> String {
        self.wait(id, "running", |r| r["state"] == "running");
        let t = Instant::now();
        loop {
            let log = std::fs::read_to_string(self.state.join("logs").join(format!("{id}.log"))).unwrap();
            if let Some(l) = log.lines().find(|l| l.starts_with("SLOT=")) {
                return l.to_string();
            }
            assert!(t.elapsed() < Duration::from_secs(30), "{id}: no slot line: {log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn waits(&self, id: &str, part: &str) -> Value {
        self.wait(id, &format!("waiting with {part:?}"), |r| r["slot_wait"].as_str().is_some_and(|w| w.contains(part)))
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        // the waiters first, so none starts while the holders are stopped
        for id in self.ids.iter().rev() {
            let _ = self.cmd(&["stop", "--force", id]).output();
        }
    }
}

const TWO: &str = "[slots.build]\ncount = 2\npaths = [\"/nowhere/a\", \"/nowhere/b\"]\n";
const ONE: &str = "[slots.build]\ncount = 1\n";

#[test]
fn the_jobs_past_the_count_wait_in_order_and_reserve_nothing() {
    let mut fx = Fx::new("order", TWO);
    let a = fx.build("a");
    assert_eq!(fx.started(&a), "SLOT=0 PATH_=/nowhere/a");
    assert!(fx.rec(&a)["slot_held_at"].is_f64(), "the queue watch needs when the slot was taken: {}", fx.rec(&a));
    let b = fx.build("b");
    assert_eq!(fx.started(&b), "SLOT=1 PATH_=/nowhere/b");
    let c = fx.build("c");
    let used = format!("build slot, used by {a} (build a), {b} (build b)");
    let r = fx.waits(&c, &used);
    assert_eq!(r["state"], "waiting", "{r}");
    for k in ["started", "mem_admitted", "mem_claim", "mem_wait", "slot_held"] {
        assert!(r.get(k).is_none_or(Value::is_null), "a slot waiter has {k}: {r}");
    }
    let d = fx.build("d");
    fx.waits(&d, "build slot");

    let said = format!("[waiting: {used}]");
    for args in [&["ls"][..], &["top"][..], &["ls", "--by", "slots-test"][..]] {
        let out = text(&fx.job(args).stdout);
        assert!(out.lines().any(|l| l.contains(&c) && l.contains("waiting") && l.contains(&said)), "{args:?}: {out}");
    }
    let rows: Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    let row = rows.as_array().unwrap().iter().find(|j| j["id"] == c.as_str()).unwrap().clone();
    assert_eq!((row["state"].as_str(), row["slot_wait"].as_str().map(|w| w.contains(&used))), (Some("waiting"), Some(true)), "{row}");
    let status: Value = serde_json::from_slice(&fx.job(&["json"]).stdout).unwrap();
    let row = status["jobs"].as_array().unwrap().iter().find(|j| j["id"] == c.as_str()).unwrap().clone();
    assert!(row["slot_wait"].as_str().unwrap().contains(&used), "{row}");

    // one slot comes free: the older waiter takes it, the younger still waits
    fx.end("a");
    assert_eq!(fx.started(&c), "SLOT=0 PATH_=/nowhere/a");
    let r = fx.waits(&d, &c);
    assert_eq!(r["state"], "waiting", "{r}");
    assert!(fx.rec(&c).get("slot_wait").is_none(), "the reason is cleared");
    fx.end("b");
    assert_eq!(fx.started(&d), "SLOT=1 PATH_=/nowhere/b");
    fx.end("c");
    fx.end("d");
    fx.wait(&d, "done", |r| r["state"] == "done");
}

#[test]
fn a_stopped_job_releases_its_slot() {
    let mut fx = Fx::new("stopped", ONE);
    let a = fx.build("a");
    fx.started(&a);
    let b = fx.build("b");
    fx.waits(&b, &a);
    let o = fx.job(&["stop", &a]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    // no paths in the config: no _PATH variable
    assert_eq!(fx.started(&b), "SLOT=0 PATH_=");
}

#[test]
fn a_job_stopped_while_it_waits_leaves_the_queue() {
    let mut fx = Fx::new("stopwait", ONE);
    let a = fx.build("a");
    fx.started(&a);
    let (b, c) = (fx.build("b"), {
        std::thread::sleep(Duration::from_millis(1100));
        fx.build("c")
    });
    fx.waits(&b, &a);
    fx.waits(&c, "build slot");
    assert!(fx.job(&["stop", &b]).status.success());
    assert_eq!(fx.wait(&b, "stopped", |r| r["state"] == "stopped")["note"], "stopped while waiting for a slot");
    fx.end("a");
    fx.started(&c);
}

#[cfg(target_os = "linux")]
#[test]
fn a_crashed_job_releases_its_slot() {
    let mut fx = Fx::new("crash", ONE);
    let a = fx.build("a");
    fx.started(&a);
    let b = fx.build("b");
    fx.waits(&b, &a);
    // the whole tree of A dies without a word: its runner and all below it
    let runner = fx.rec(&a)["unit_pid"].as_i64().unwrap() as i32;
    let all = job::run::ptable::snapshot().unwrap();
    let mut tree = job::run::ptable::descendants(&all, runner);
    tree.push(runner);
    for p in tree {
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
    fx.started(&b);
    assert_eq!(fx.rec(&a)["state"], "lost");
}

#[test]
fn an_unknown_slot_name_is_refused_with_the_names_that_exist() {
    let mut fx = Fx::new("unknown", "[slots.build]\ncount = 1\n[slots.licence]\ncount = 2\n");
    let (o, _) = fx.submit("x", &["--slot", "biuld"], "true");
    let err = text(&o.stderr);
    assert!(!o.status.success() && err.contains("no slot named \"biuld\"") && err.contains("build, licence"), "{err}");
    let (o, _) = fx.submit("x", &["--slot", "build", "--slot", "build"], "true");
    assert!(!o.status.success() && text(&o.stderr).contains("--slot build is given twice"), "{}", text(&o.stderr));
    assert!(std::fs::read_dir(fx.state.join("jobs")).map_or(true, |d| d.count() == 0), "a refused job left a record");
    let mut none = Fx::new("noslots", "");
    let (o, _) = none.submit("x", &["--slot", "build"], "true");
    assert!(!o.status.success() && text(&o.stderr).contains("the config has no [slots]"), "{}", text(&o.stderr));
}
