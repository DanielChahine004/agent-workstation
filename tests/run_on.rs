//! `job run --on MACHINE` end to end on the Posix back-end with a stand-in `ssh` first on PATH (it runs the remote script here, under a
//! made-up remote HOME), so no real machine is contacted: refusals, the code copy, the command's quoting, `--fetch`, the record's `on`
//! field and the per-machine queue.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))] // the fixture parts only the Linux-gated tests use

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn sh(cwd: &Path, prog: &str, args: &[&str]) -> String {
    let o = Command::new(prog).args(args).current_dir(cwd).output().unwrap();
    assert!(o.status.success(), "{prog} {args:?}: {}", text(&o.stderr));
    text(&o.stdout).trim().to_string()
}

/// The stand-in `ssh` and the machine's `pixi`, written once per test process.
fn shared_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("run_on").join(format!("bin-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let files = [
            ("ssh", "#!/bin/bash\nwhile [ \"$1\" = -o ]; do shift 2; done\nexport HOME=\"$(cat \"$(dirname \"$0\")/homes/$1\")\"; shift\nexec bash -c \"$*\"\n"),
            // `pixi install|run --frozen [--no-install] --manifest-path M`: the environment is `<M's folder>/.pixi/envs/default`, and `installed_lock`
            // there says which lock it holds. As the real pixi: `run` without `--no-install` reinstalls an environment that holds another lock.
            // As pixi 0.84.2 too: an install records the environment's path, and a later use through another path (a link) is refused.
            // `$HOME/installs` gets a line per install; `$HOME/install_fails` makes an install fail.
            ("pixi", "#!/bin/bash\nsub=$1; shift\n[ \"$1\" = --frozen ] || exit 9; shift\nkeep=; [ \"$1\" = --no-install ] && { keep=1; shift; }\n[ \"$1\" = --manifest-path ] || exit 9\nd=$(dirname \"$2\"); shift 2\ne=\"$d/.pixi/envs/default\"\ninstall() { [ ! -e \"$HOME/install_fails\" ] || exit 1; mkdir -p \"$e\" && sleep 1 && cp \"$d/pixi.lock\" \"$e/installed_lock\" && mkdir -p \"$e/conda-meta\" && echo \"$e/conda-meta\" > \"$e/conda-meta/pixi_env_prefix\" && echo \"$d\" >> \"$HOME/installs\"; }\nif [ $sub = install ]; then install; exit; fi\n[ $sub = run ] || exit 9\nr=\"$e/conda-meta/pixi_env_prefix\"; [ ! -f \"$r\" ] || [ \"$(cat \"$r\")\" = \"$e/conda-meta\" ] || { echo 'the environment directory has moved' >&2; exit 7; }\nif [ -n \"$keep\" ]; then [ -f \"$e/installed_lock\" ] || { echo 'no environment' >&2; exit 8; }\nelif [ -f \"$d/pixi.lock\" ] && ! cmp -s \"$d/pixi.lock\" \"$e/installed_lock\"; then install || exit; fi\nexec \"$@\"\n"),
        ];
        for (name, body) in files {
            std::fs::write(d.join(name), body).unwrap();
            std::fs::set_permissions(d.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        d
    })
    .clone()
}

struct Fx {
    state: PathBuf,
    repo: PathBuf,
    remote: PathBuf,
    out: PathBuf,
    bin: PathBuf,
    cfg: PathBuf,
    pushed: String,
    ids: Vec<String>,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("run_on").join(format!("{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (state, repo, remote, out, bare) = (dir.join("state"), dir.join("proj"), dir.join("remote"), dir.join("out"), dir.join("bare.git"));
        for d in [&state, &remote] {
            std::fs::create_dir_all(d).unwrap();
        }
        // the machine: its alias is its HOME; `ssh [opts] HOME SCRIPT` runs SCRIPT here under that HOME, and its pixi runs the command after
        // `run --frozen --manifest-path M`. The two executables are written once per process (a file written while another test forks can
        // fail to start with "text file busy"); the machine's pixi is a link to the shared one.
        let shared = shared_bin();
        std::fs::create_dir_all(shared.join("homes")).unwrap();
        let alias = format!("m{}-{n}", std::process::id());
        std::fs::write(shared.join("homes").join(&alias), remote.display().to_string()).unwrap();
        std::fs::create_dir_all(remote.join(".pixi/bin")).unwrap();
        std::os::unix::fs::symlink(shared.join("pixi"), remote.join(".pixi/bin/pixi")).unwrap();
        let bin = shared;
        // the project repo with one pushed commit, and the machine's first code folder at that commit
        sh(&dir, "git", &["init", "-q", "--bare", bare.to_str().unwrap()]);
        sh(&dir, "git", &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        for (k, v) in [("user.email", "t@t"), ("user.name", "t")] {
            sh(&repo, "git", &["config", k, v]);
        }
        std::fs::write(repo.join("pixi.toml"), "env one\n").unwrap();
        std::fs::write(repo.join("pixi.lock"), "lock one\n").unwrap();
        sh(&repo, "git", &["add", "-A"]);
        sh(&repo, "git", &["commit", "-qm", "one"]);
        sh(&repo, "git", &["remote", "add", "origin", bare.to_str().unwrap()]);
        sh(&repo, "git", &["push", "-q", "origin", "main"]);
        let pushed = sh(&repo, "git", &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(remote.join("w/h_base")).unwrap();
        std::fs::write(remote.join("w/h_base/.job_commit"), format!("{pushed}\n")).unwrap();
        // the hand-made first folder, its environment a link, as on a real machine
        let env = remote.join("shared_env/envs/default");
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("installed_lock"), "lock one\n").unwrap();
        std::os::unix::fs::symlink(remote.join("shared_env"), remote.join("w/h_base/.pixi")).unwrap();
        let cfg = dir.join("machines.toml");
        std::fs::write(&cfg, format!("[node1]\nssh = \"{alias}\"\nroot = \"~/w\"\n")).unwrap();
        Fx { state, repo, remote, out, bin, cfg, pushed, ids: vec![] }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(self.state.parent().unwrap());
        c.args(args)
            .current_dir(&self.repo)
            .env("PATH", format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap()))
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", &self.state)
            .env("JOB_MACHINES", &self.cfg)
            .env("JOB_NEVER_ON", "banned1")
            .env("JOB_BACKEND", "posix")
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "run-on-test")
            .env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    /// `job run --why .. --eta 1m <extra> -- <cmd>`; the job id on success.
    fn run(&mut self, extra: &[&str], cmd: &[&str]) -> (Output, String) {
        let mut a = vec!["run", "--why", "run on test", "--step", "none", "--eta", "1m"];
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

    fn show(&self, id: &str) -> serde_json::Value {
        serde_json::from_slice(&self.job(&["show", id]).stdout).unwrap()
    }

    fn wait_state(&self, id: &str, want: &str) -> serde_json::Value {
        for _ in 0..120 {
            let s = self.show(id);
            if s["state"].as_str() == Some(want) {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("job {id} never reached {want}: {}", self.show(id));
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
fn run_help_lists_the_on_options() {
    let fx = Fx::new("help");
    let h = text(&fx.job(&["run", "--help"]).stdout);
    for o in ["--on MACHINE", "--gpu-mem GB", "--code COMMIT", "--fetch GLOB", "--fetch-to DIR", "--share"] {
        assert!(h.contains(o), "{o} missing from:\n{h}");
    }
}

#[test]
fn refusals_name_the_cause_and_register_nothing() {
    let mut fx = Fx::new("refuse");
    let cases: [(&[&str], &str); 6] = [
        (&["--on", "nowhere"], "unknown machine \"nowhere\"; known: node1"),
        (&["--on", "banned1"], "never allowed"),
        (&["--fetch", "*.json"], "only go with --on MACHINE"),
        (&["--on", "node1", "--gpu"], "--gpu is the PC's GPU queue"),
        (&["--on", "node1", "--code", "deadbeef"], "git rev-parse"),
        (&["--share"], "only go with --on MACHINE"),
    ];
    for (extra, want) in cases {
        let (o, _) = fx.run(extra, &["true"]);
        assert!(!o.status.success(), "{extra:?} was accepted: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains(want), "{extra:?}: {}", text(&o.stderr));
    }
    // an unpushed commit
    std::fs::write(fx.repo.join("x.txt"), "x").unwrap();
    sh(&fx.repo, "git", &["add", "-A"]);
    sh(&fx.repo, "git", &["commit", "-qm", "local"]);
    let (o, _) = fx.run(&["--on", "node1"], &["true"]);
    assert!(text(&o.stderr).contains("is not pushed"), "{}", text(&o.stderr));
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0, "a refused run leaves no record");
}

#[test]
fn a_shared_machines_limits_refuse_before_anything_is_sent_there() {
    let mut fx = Fx::new("limits");
    let base = std::fs::read_to_string(&fx.cfg).unwrap();
    std::fs::write(&fx.cfg, format!("{base}gpu_only = true\nmax_threads = 2\n")).unwrap();
    let cases: [(&[&str], &str); 4] = [
        (&["--on", "node1"], "machine node1 takes only GPU jobs (gpu_only): add --gpu"),
        (&["--on", "node1", "--gpu", "--threads", "3"], "max_threads = 2"),
        (&["--on", "node1", "--gpu", "--gpu-mem", "4"], "gpu_pick"),
        (&["--gpu-mem", "4"], "only go with --on MACHINE"),
    ];
    for (extra, want) in cases {
        let (o, _) = fx.run(extra, &["true"]);
        assert!(!o.status.success() && text(&o.stderr).contains(want), "{extra:?}: {}", text(&o.stderr));
    }
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0, "a refused run leaves no record");
    let made = std::fs::read_dir(fx.remote.join("w")).unwrap().count();
    assert_eq!(made, 1, "no code was copied to the machine");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_gpu_job_on_a_machine_takes_its_gpu_not_the_pcs_and_gets_the_capped_threads() {
    let mut fx = Fx::new("ongpu");
    let base = std::fs::read_to_string(&fx.cfg).unwrap();
    std::fs::write(&fx.cfg, format!("{base}gpu_only = true\nmax_threads = 1\n")).unwrap();
    let (o, id) = fx.run(&["--on", "node1", "--gpu", "--wait"], &["echo threads=$OMP_NUM_THREADS"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let s = fx.show(&id);
    assert_eq!((s["gpu"].as_bool(), s["on_gpu"].as_bool(), s["threads"].as_i64()), (Some(false), Some(true), Some(1)), "{s}");
    assert!(text(&fx.job(&["logs", &id]).stdout).contains("threads=1\n"));
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_run_goes_to_the_machine_fetches_on_success_and_shows_its_machine() {
    let mut fx = Fx::new("e2e");
    let out = fx.out.display().to_string();
    // JOB_CODE and HOME must be the machine's; the command's own quote and space must survive; one result file comes back
    let script = "mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\"; echo skip > \"$JOB_CODE/results/s.dat\"; echo \"home=$HOME code=$JOB_CODE pwd=$(pwd) threads=$OMP_NUM_THREADS it's\"";
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--fetch", "r*.txt", "--fetch-to", &out, "--threads", "3", "--wait"], &[script]);
    let so = text(&o.stdout);
    assert!(o.status.success(), "{so}{}", text(&o.stderr));
    let show = fx.show(&id);
    let code_dir = show["code_dir"].as_str().unwrap().to_string();
    assert!(code_dir.starts_with(&format!("{}/w/h_{}-", fx.remote.display(), &fx.pushed[..7])), "{code_dir}");
    assert_eq!(
        (show["state"].as_str(), show["on"].as_str(), show["code"].as_str(), show["code_dir"].as_str(), show["share"].as_bool()),
        (Some("done"), Some("node1"), Some(fx.pushed.as_str()), Some(code_dir.as_str()), Some(false)),
        "{show}"
    );
    assert_eq!(show["fetched"], serde_json::json!(["r1.txt"]));
    assert_eq!(show["mem_need"].as_u64(), Some(100 << 20), "an --on job needs only its ssh client's memory here");
    assert_ne!(show["name"].as_str(), Some("ssh"), "the name comes from the user's command, not from the ssh call");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains(&format!("home={} code={code_dir} pwd={}/w/proj threads=3 it's", fx.remote.display(), fx.remote.display())), "{log}");
    assert!(log.contains("### fetched 1 file(s) into ") && log.contains("r1.txt"), "{log}");
    assert_eq!(std::fs::read_to_string(fx.out.join("r1.txt")).unwrap(), "ok\n");
    assert!(!fx.out.join("s.dat").exists(), "only the pattern comes back");
    assert!(PathBuf::from(&code_dir).join("pixi.toml").exists() && PathBuf::from(&code_dir).join(".job_commit").exists());
    // ls --json and the status carry the machine
    let ls: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "-a", "--json"]).stdout).unwrap();
    let row = ls.as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).unwrap();
    assert_eq!((row["on"].as_str(), row["code"].as_str(), row["fetched"].clone()), (Some("node1"), Some(fx.pushed.as_str()), serde_json::json!(["r1.txt"])));
    let status: serde_json::Value = serde_json::from_slice(&fx.job(&["json"]).stdout).unwrap();
    let j = status["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).expect("the job is in the status");
    assert_eq!(j["node"].as_str(), Some("node1"), "the status puts the job in its machine's column, read from the record's `on`");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_failed_command_is_not_fetched_and_a_failed_fetch_fails_the_job() {
    let mut fx = Fx::new("fetchfail");
    let out = fx.out.display().to_string();
    let (_, id) = fx.run(&["--on", "node1", "--fetch", "*.txt", "--fetch-to", &out], &["mkdir -p \"$JOB_CODE/results\"; echo 1 > \"$JOB_CODE/results/a.txt\"; exit 5"]);
    let s = fx.wait_state(&id, "failed");
    assert_eq!(s["exit"].as_i64(), Some(5));
    assert!(!fx.out.exists(), "nothing is fetched after a failed run");
    let (_, id2) = fx.run(&["--on", "node1", "--fetch", "nothing*.txt", "--fetch-to", &out, "--retry"], &["true"]);
    let s2 = fx.wait_state(&id2, "failed");
    let note = s2["note"].as_str().unwrap();
    assert!(note.contains("fetch from node1 failed: fetch of \"nothing*.txt\" from node1 failed (rsync exit"), "{s2}");
    assert_eq!(s2["exit"].as_i64(), Some(0), "the command itself succeeded");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn jobs_on_one_machine_run_one_at_a_time_in_order_and_share_runs_beside() {
    let mut fx = Fx::new("queue");
    let gate = fx.out.join("a_may_end");   // a runs until the test has seen the others wait, however slow the machine
    let (o, a) = fx.run(&["--on", "node1"], &[&format!("while [ ! -e {} ]; do sleep 0.1; done", gate.display())]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    fx.wait_state(&a, "running");
    let (_, b) = fx.run(&["--on", "node1"], &["echo second"]);
    let (_, c) = fx.run(&["--on", "node1"], &["echo third"]);
    let (_, sh) = fx.run(&["--on", "node1", "--share"], &["echo shared"]);
    // the shared job starts at once; the two exclusive ones wait, b first
    fx.wait_state(&sh, "done");
    // b's note names the shared job too until b looks again after it ended
    let want = format!("waiting for node1: running {a}");
    let t = std::time::Instant::now();
    let mut sb = fx.wait_state(&b, "waiting");
    while sb["note"].as_str() != Some(want.as_str()) {
        assert!(t.elapsed().as_secs() < 60, "b's note is not {want:?}: {sb}");
        std::thread::sleep(std::time::Duration::from_millis(250));
        sb = fx.wait_state(&b, "waiting");
    }
    let mut c_note = String::new();
    for _ in 0..40 {
        c_note = fx.show(&c)["note"].as_str().unwrap_or("").to_string();
        if c_note.contains("queued behind") || c_note.contains("running") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(c_note.starts_with("waiting for node1: running"), "{c_note}");
    // the PC's own memory check is not used: nothing about memory in the notes
    assert!(fx.show(&b).get("mem_wait").is_none_or(|v| v.is_null()));
    std::fs::create_dir_all(&fx.out).unwrap();
    std::fs::write(&gate, "").unwrap();
    fx.wait_state(&a, "done");
    let (sb, sc) = (fx.wait_state(&b, "done"), fx.wait_state(&c, "done"));
    assert!(sb["started"].as_f64().unwrap() <= sc["started"].as_f64().unwrap(), "b joined first, so it starts first");
    assert!(sb["started"].as_f64().unwrap() >= fx.show(&a)["ended"].as_f64().unwrap() - 0.5, "b waited for a");
}

/// Kill the follower of job `id`'s run (the `tail` the ssh call runs): what a lost link does to the job on this PC.
#[cfg(target_os = "linux")]
fn drop_link(fx: &Fx, id: &str) {
    let log = format!("{}/w/proj/.job/{id}/log", fx.remote.display());
    for _ in 0..80 {
        if Command::new("pkill").args(["-KILL", "-f", &format!("tail -n \\+1 -F --pid=[0-9]+ {log}")]).status().unwrap().success() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("no follower of {id} to kill");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_lost_link_fails_the_job_but_not_the_run_and_reattach_follows_it_and_fetches() {
    let mut fx = Fx::new("reattach");
    let out = fx.out.display().to_string();
    let script = "echo started; sleep 3; mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\"; echo finished";
    let (_, id) = fx.run(&["--on", "node1", "--project", "proj", "--fetch", "r*.txt", "--fetch-to", &out], &[script]);
    drop_link(&fx, &id);
    let s = fx.wait_state(&id, "failed");
    assert!(!fx.out.join("r1.txt").exists(), "{s}");
    let run_dir = fx.remote.join("w/proj/.job").join(&id);
    assert!(!run_dir.join("exit").exists(), "the run had not ended when the link dropped");
    // On a real machine the run goes on after the link drops. Here the machine is this PC, so the job's end killed the run with the
    // job's other processes (the unit test in src/run/on.rs follows a live run); write what the run would have left when it ended.
    let results = PathBuf::from(fx.show(&id)["code_dir"].as_str().unwrap()).join("results");
    std::fs::create_dir_all(&results).unwrap();
    std::fs::write(results.join("r1.txt"), "ok\n").unwrap();
    std::fs::write(run_dir.join("log"), "started\nfinished\n").unwrap();
    std::fs::write(run_dir.join("exit"), "0\n").unwrap();
    let o = fx.job(&["reattach", &id]);
    let so = text(&o.stdout);
    assert!(o.status.success(), "{so}{}", text(&o.stderr));
    let new = so.split_whitespace().next().unwrap().to_string();
    fx.ids.push(new.clone());
    assert!(so.contains(&format!("follows the run of {id} on node1")), "{so}");
    let mut s2 = fx.show(&new);
    for _ in 0..120 {
        s2 = fx.show(&new);
        if matches!(s2["state"].as_str(), Some("done" | "failed" | "stopped" | "lost")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(s2["state"].as_str(), Some("done"), "{} {} {}", s2["state"], s2["note"], text(&fx.job(&["logs", &new]).stdout));
    assert_eq!((s2["reattach_of"].as_str(), s2["fetched"].clone()), (Some(id.as_str()), serde_json::json!(["r1.txt"])), "{s2}");
    let log = text(&fx.job(&["logs", &new]).stdout);
    assert!(log.contains("following the run already started") && log.contains("started\nfinished"), "{log}");
    assert_eq!(std::fs::read_to_string(fx.out.join("r1.txt")).unwrap(), "ok\n");
    // run again, the follower is a fresh run of the original, in a run folder of its own
    let a = text(&fx.job(&["again", &new]).stdout);
    let again = a.split_whitespace().next().unwrap().to_string();
    let cmd = fx.show(&again)["cmd"].as_str().unwrap().to_string();
    assert!(cmd.contains("\"J=$JOB_ID; \"") && !cmd.contains(&format!("J={id}")), "{cmd}");
    let _ = fx.job(&["stop", &again]);
    // a job that is not a cluster job is refused by name
    let (_, here) = fx.run(&["--wait"], &["true"]);
    let r = fx.job(&["reattach", &here]);
    assert!(!r.status.success() && text(&r.stderr).contains("is not a cluster job"), "{}", text(&r.stderr));
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_a_cluster_job_stops_its_run_on_the_machine() {
    let mut fx = Fx::new("stopremote");
    let (_, id) = fx.run(&["--on", "node1", "--project", "proj"], &["sleep 60"]);
    let pid_file = fx.remote.join("w/proj/.job").join(&id).join("pid");
    for _ in 0..80 {
        if pid_file.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
    let o = fx.job(&["stop", &id]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    fx.wait_state(&id, "stopped");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains("### stopping the run on node1: the run on the machine was stopped"), "{log}");
    for _ in 0..50 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the run on the machine (pid {pid}) is still going after the stop");
}

/// The lock a job's environment holds, read by the job itself through its code folder.
#[cfg(target_os = "linux")]
const ENV_LOCK: &str = "cat \"$JOB_CODE/.pixi/envs/default/installed_lock\"";

#[cfg(target_os = "linux")]
impl Fx {
    /// Commit `text` as `file` and push it.
    fn push(&self, file: &str, text: &str) -> String {
        std::fs::write(self.repo.join(file), text).unwrap();
        sh(&self.repo, "git", &["add", "-A"]);
        sh(&self.repo, "git", &["commit", "-qm", "next"]);
        sh(&self.repo, "git", &["push", "-q", "origin", "main"]);
        sh(&self.repo, "git", &["rev-parse", "HEAD"])
    }

    /// The environment the code folder of job `id` uses, links resolved.
    fn env_of(&self, id: &str) -> PathBuf {
        let code = self.show(id)["code_dir"].as_str().unwrap().to_string();
        std::fs::canonicalize(Path::new(&code).join(".pixi")).unwrap()
    }

    fn installs(&self) -> usize {
        // fallback: no file means no install has run
        std::fs::read_to_string(self.remote.join("installs")).map_or(0, |t| t.lines().count())
    }
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_start_with_another_lock_leaves_a_running_jobs_environment_as_it_was() {
    let mut fx = Fx::new("twolocks");
    let gate = fx.out.join("a_may_end");
    let script = format!("{ENV_LOCK}; while [ ! -e {} ]; do sleep 0.1; done; {ENV_LOCK}", gate.display());
    let (o, a) = fx.run(&["--on", "node1"], &[&script]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    for _ in 0..80 {
        if text(&fx.job(&["logs", &a]).stdout).contains("lock one") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // a second tree with another lock, and the folder someone made by hand for it: newer, with the same environment link
    let two = fx.push("pixi.lock", "lock two\n");
    let hand = fx.remote.join("w/h_hand");
    std::fs::create_dir_all(&hand).unwrap();
    std::fs::write(hand.join(".job_commit"), format!("{two}\n")).unwrap();
    std::os::unix::fs::symlink(fx.remote.join("shared_env"), hand.join(".pixi")).unwrap();
    let (o, b) = fx.run(&["--on", "node1", "--share", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(text(&fx.job(&["logs", &b]).stdout).contains("lock two"), "the second job runs on its own lock");
    std::fs::create_dir_all(&fx.out).unwrap();
    std::fs::write(&gate, "").unwrap();
    fx.wait_state(&a, "done");
    let log = text(&fx.job(&["logs", &a]).stdout);
    assert_eq!(log.matches("lock one").count(), 2, "a's environment changed while it ran:\n{log}");
    assert!(!log.contains("lock two"), "{log}");
    assert_eq!(std::fs::read_to_string(fx.remote.join("shared_env/envs/default/installed_lock")).unwrap(), "lock one\n");
    assert_ne!(fx.env_of(&a), fx.env_of(&b));
    assert!(text(&o.stderr).contains(fx.env_of(&b).parent().unwrap().to_str().unwrap()), "the start names the environment folder: {}", text(&o.stderr));
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn equal_locks_share_one_environment_and_nothing_is_installed_again() {
    let mut fx = Fx::new("samelock");
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    fx.push("run.py", "print(2)\n");
    let (o, b) = fx.run(&["--on", "node1", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_ne!(fx.show(&a)["code_dir"], fx.show(&b)["code_dir"]);
    assert_eq!(fx.env_of(&a), fx.env_of(&b));
    assert_eq!(fx.installs(), 1, "the hand-made environment lists no conda packages, so one is installed, once");
    assert!(text(&o.stderr).contains("installed before, reused"), "{}", text(&o.stderr));
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn two_starts_with_a_new_lock_install_it_once_and_a_failed_install_fails_loudly_and_is_retried() {
    let mut fx = Fx::new("together");
    fx.push("pixi.lock", "lock two\n");
    std::fs::write(fx.remote.join("install_fails"), "").unwrap();
    let (o, bad) = fx.run(&["--on", "node1", "--wait"], &["echo ran"]);
    assert!(!o.status.success());
    let log = text(&fx.job(&["logs", &bad]).stdout);
    assert!(log.contains("environment: refused: pixi install failed") && !log.contains("\nran\n"), "{log}");
    std::fs::rename(fx.remote.join("install_fails"), fx.remote.join("install_fails.off")).unwrap();
    let (_, a) = fx.run(&["--on", "node1", "--share", "--retry"], &[ENV_LOCK]);
    let (_, b) = fx.run(&["--on", "node1", "--share", "--retry"], &[ENV_LOCK]);
    for id in [&a, &b] {
        fx.wait_state(id, "done");
        let log = text(&fx.job(&["logs", id]).stdout);
        assert!(log.contains("lock two"), "{log}");
    }
    assert_eq!(fx.installs(), 1);
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_cluster_job_held_from_before_environments_per_lock_does_not_start() {
    let mut fx = Fx::new("oldheld");
    let (o, id) = fx.run(&["--on", "node1", "--hold"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let rec = fx.state.join("jobs").join(format!("{id}.json"));
    let now = std::fs::read_to_string(&rec).unwrap();
    assert!(now.contains("run --frozen --no-install "));
    std::fs::write(&rec, now.replace("run --frozen --no-install ", "run --frozen ")).unwrap();
    let o = fx.job(&["start", &id]);
    assert!(!o.status.success() && (text(&o.stderr) + &text(&o.stdout)).contains("submit it again with job run"), "{}{}", text(&o.stdout), text(&o.stderr));
}
