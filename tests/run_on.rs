//! `job run --on MACHINE` end to end on the Posix back-end with a stand-in `ssh` first on PATH (it runs the remote script here, under a
//! made-up remote HOME), so no real machine is contacted: refusals, the code copy, the command's quoting, `--fetch`, the record's `on`
//! field and the per-machine queue.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))] // the fixture parts only the Linux-gated tests use

mod common;

#[cfg(target_os = "linux")]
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

/// The machine's stand-in `pixi`, which does what pixi 0.84.2 was seen to do (25 Dec 2026). The manifest is the one `--manifest-path`
/// names, else the nearest `pixi.toml` at or above the working folder, else the one of the `pixi run` it was called under; the environment `<its folder>/.pixi/envs/<-e NAME or default>`
/// holds `installed_lock` and `installed_manifest`. `--frozen` and `--no-install` are also read from `PIXI_FROZEN` and
/// `PIXI_NO_INSTALL`. `install [--all]` writes the environment (`--all`: the environment `extra` too). `run` without `--no-install`
/// installs when the environment does not hold the folder's manifest and lock; with it, and with no environment, the command runs with
/// the system's tools and no error. `$HOME/installs` gets a line per install with its nice level; `$HOME/install_fails` makes an install
/// fail; while `$HOME/install_hangs` is there an install stops half-way, having written `$HOME/install_hanging`.
const PIXI: &str = r#"#!/bin/bash
sub=$1; shift
keep=${PIXI_NO_INSTALL:+1}; all=; m=; name=default
while :; do
    case $1 in
        --frozen) shift ;;
        --no-install) keep=1; shift ;;
        --all) all=1; shift ;;
        -e) name=$2; shift 2 ;;
        --manifest-path) m=$2; shift 2 ;;
        *) break ;;
    esac
done
if [ -n "$m" ]; then
    [ -f "$m" ] || { echo "pixi: no manifest $m" >&2; exit 6; }
    d=$(dirname "$m")
else
    d=$PWD
    while [ ! -f "$d/pixi.toml" ]; do
        if [ "$d" = / ]; then
            [ -n "$PIXI_PROJECT_MANIFEST" ] || { echo "pixi: no manifest at or above $PWD" >&2; exit 6; }
            d=$(dirname "$PIXI_PROJECT_MANIFEST"); break
        fi
        d=$(dirname "$d")
    done
fi
e="$d/.pixi/envs/$name"
install() {
    [ ! -e "$HOME/install_fails" ] || { echo "pixi: install failed: No space left on device" >&2; exit 1; }
    echo "$d nice=$(nice)" >> "$HOME/installs"
    mkdir -p "$e/conda-meta" || exit 1
    echo half > "$e/half_written"
    if [ -e "$HOME/install_hangs" ]; then : > "$HOME/install_hanging"; sleep 600; fi
    sleep 1
    cp "$d/pixi.lock" "$e/installed_lock" && cp "$d/pixi.toml" "$e/installed_manifest" && rm "$e/half_written" || exit 1
    if [ -n "$all" ]; then mkdir -p "$d/.pixi/envs/extra" && cp "$d/pixi.lock" "$d/.pixi/envs/extra/installed_lock" || exit 1; fi
}
case $sub in
    install) install ;;
    run)
        if [ -z "$keep" ]; then
            { cmp -s "$d/pixi.lock" "$e/installed_lock" && cmp -s "$d/pixi.toml" "$e/installed_manifest"; } || install
        fi
        export PIXI_PROJECT_MANIFEST="$d/pixi.toml"
        if [ -d "$e" ]; then export PIXI_ENV="$e"; fi
        exec "$@" ;;
    *) exit 9 ;;
esac
"#;

/// The stand-in `ssh` and the machine's `pixi`, written once per test process.
fn shared_bin() -> std::sync::Arc<common::Tmp> {
    static BIN: std::sync::Mutex<std::sync::Weak<common::Tmp>> = std::sync::Mutex::new(std::sync::Weak::new());
    common::shared_tmp(&BIN, "run_on-bin", |d| {
        let files = [
            ("ssh", "#!/bin/bash\nwhile [ \"$1\" = -o ]; do shift 2; done\nexport HOME=\"$(cat \"$(dirname \"$0\")/homes/$1\")\"; shift\n[ ! -e \"$HOME/no_link\" ] || { echo 'ssh: connect to host: No route to host' >&2; exit 255; }\nif [ -e \"$HOME/unkillable\" ]; then kill() { :; }; export -f kill; fi\nexec bash -c \"$*\"\n"),
            ("pixi", PIXI),
        ];
        for (name, body) in files {
            job::core::exe::write_exe(&d.join(name), body, 0o755).unwrap();
        }
    })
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
    /// Variables set on every command of this fixture, over the common ones.
    env: Vec<(&'static str, String)>,
    _dir: common::Tmp,
    _shared: std::sync::Arc<common::Tmp>,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp_outside_checkout(format!("run_on/{name}-{}-{n}", std::process::id()));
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
        let bin = shared.to_path_buf();
        // the project repo with one pushed commit, and the machine's first code folder at that commit
        sh(&dir, "git", &["init", "-q", "--bare", bare.to_str().unwrap()]);
        sh(&dir, "git", &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        for (k, v) in [("user.email", "t@t"), ("user.name", "t")] {
            sh(&repo, "git", &["config", k, v]);
        }
        std::fs::write(repo.join("pixi.toml"), "[workspace]\nname = \"one\"\n[tasks]\nfit = \"python fit.py\"\n").unwrap();
        std::fs::write(repo.join("pixi.lock"), "lock one\n").unwrap();
        sh(&repo, "git", &["add", "-A"]);
        sh(&repo, "git", &["commit", "-qm", "one"]);
        sh(&repo, "git", &["remote", "add", "origin", bare.to_str().unwrap()]);
        sh(&repo, "git", &["push", "-q", "origin", "main"]);
        let pushed = sh(&repo, "git", &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(remote.join("w/h_base")).unwrap();
        std::fs::write(remote.join("w/h_base/.job_commit"), format!("{pushed}\n")).unwrap();
        std::fs::write(remote.join("w/h_base/.job_files"), format!("{}\npixi.lock\npixi.toml\n", remote.join("w/h_base").display())).unwrap();
        // the hand-made first folder of the old layout, its environment a link to one other folders share, as on a real machine
        let env = remote.join("shared_env/envs/default");
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("installed_lock"), "lock one\n").unwrap();
        std::fs::write(remote.join("w/h_base/pixi.toml"), "[workspace]\nname = \"one\"\n").unwrap();
        std::fs::write(remote.join("w/h_base/pixi.lock"), "lock one\n").unwrap();
        std::fs::write(remote.join("w/h_base/data.bin"), "untracked\n").unwrap();
        std::os::unix::fs::symlink(remote.join("shared_env"), remote.join("w/h_base/.pixi")).unwrap();
        let cfg = dir.join("machines.toml");
        // the waits of an environment's install, short for the tests
        std::fs::write(&cfg, format!("[node1]\nssh = \"{alias}\"\nroot = \"~/w\"\nenv = {{ JOB_ENV_BEAT = \"1\", JOB_ENV_POLL = \"1\", JOB_ENV_STALE = \"4\" }}\n")).unwrap();
        Fx { state, repo, remote, out, bin, cfg, pushed, ids: vec![], env: vec![], _dir: dir, _shared: shared }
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
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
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
        // an installed environment's folders are read-only: give them back, so the test folder can be removed
        let _ = Command::new("chmod").args(["-R", "u+w"]).arg(&self.remote).output();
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

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_score_run_on_a_machine_gets_job_score_and_leaves_the_status_here() {
    let mut fx = Fx::new("onscore");
    // under the temp folder, not target/: a machine's sealed_rule would hide a folder of this name from later jobs
    let beside = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("run_on").join(format!("onscore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&beside);
    let dir = beside.join(format!("data_{}", "sealed"));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap().display().to_string();
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--score", "--sealed", &dir, "--wait"], &["echo score=${JOB_SCORE-unset}"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains("\nscore=1\n"), "{log}");
    let file = std::fs::read_to_string(Path::new(&dir).parent().unwrap().join("SEALED_STATUS.json")).unwrap();
    let file: serde_json::Value = serde_json::from_str(&file).unwrap();
    let e = &file[format!("data_{}", "sealed")];
    let run = &e["scored"][0];
    assert_eq!((run["job"].as_str(), run["commit"].as_str()), (Some(id.as_str()), Some(fx.pushed.as_str())), "{file}");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn an_on_job_gets_the_pushed_commit_as_clean_whatever_the_folder_holds() {
    let mut fx = Fx::new("oncommit");
    std::fs::write(fx.repo.join("pixi.lock"), "edited here, not pushed\n").unwrap();
    let (o, id) = fx.run(&["--on", "node1", "--wait"], &["echo commit=$JOB_COMMIT dirty=$JOB_DIRTY"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let s = fx.show(&id);
    assert_eq!((s["commit"].as_str(), s["dirty"].as_bool()), (Some(fx.pushed.as_str()), Some(false)), "{s}");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains(&format!("commit={} dirty=0\n", fx.pushed)), "{log}");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn the_host_reserve_leaves_a_job_on_a_machine_alone() {
    let mut fx = Fx::new("onreserve");
    fx.env.push(("JOB_HOST_RESERVE", "4".into()));
    // more threads than the reserve would leave of this machine's, so a clamp would show
    let many = "4096";
    let (first, _) = fx.run(&["--on", "node1", "--threads", many], &["sleep 20"]);
    assert!(first.status.success(), "{}", text(&first.stderr));
    let (o, id) = fx.run(&["--on", "node1", "--threads", many, "--wait"], &["echo threads=$JOB_THREADS"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let e = text(&o.stderr);
    assert!(!e.contains("kept for the host") && !e.contains("share the project's cores"), "{e}");
    assert_eq!(fx.show(&id)["threads"].as_i64(), Some(4096));
    assert!(text(&fx.job(&["logs", &id]).stdout).contains("\nthreads=4096\n"));
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_rerun_of_a_job_on_a_machine_keeps_its_threads_under_a_host_reserve() {
    let mut fx = Fx::new("onrerun");
    fx.env.push(("JOB_HOST_RESERVE", "4".into()));
    let (o, id) = fx.run(&["--on", "node1", "--threads", "4096", "--wait"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = fx.job(&["again", &id]);
    let out = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(o.status.success() && !out.contains("kept for the host"), "{out}");
    let new = text(&o.stdout).split_whitespace().next().expect("a new id").to_string();
    fx.ids.push(new.clone());
    assert_eq!(fx.show(&new)["threads"].as_i64(), Some(4096), "{out}");
}

#[test]
fn refusals_name_the_cause_and_register_nothing() {
    let mut fx = Fx::new("refuse");
    let cases: [(&[&str], &str); 6] = [
        (&["--on", "nowhere"], "unknown machine \"nowhere\"; known: node1"),
        (&["--on", "banned1"], "never allowed"),
        (&["--fetch-to", "d"], "only go with --on MACHINE"),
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
    assert!(code_dir.starts_with(&format!("{}/w/env_", fx.remote.display())) && code_dir.ends_with(&format!("/code/h_{}", &fx.pushed[..7])), "{code_dir}");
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
    assert!(PathBuf::from(&code_dir).join("data.bin").exists() && PathBuf::from(&code_dir).join(".job_commit").exists());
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
        if Command::new("pkill").args(["-KILL", "-f", &format!("tail -c \\+1 -F --pid=[0-9]+ {log}")]).status().unwrap().success() {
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
    // a long run is followed with no new review: the follower starts no new work
    let set_eta = |job: &str, eta: &str| {
        let p = fx.state.join("jobs").join(format!("{job}.json"));
        let mut r: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        r["eta"] = serde_json::json!(eta);
        std::fs::write(p, r.to_string()).unwrap();
    };
    set_eta(&id, "3h");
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
    // run again, it is new work: a long one needs a review
    let r = fx.job(&["again", &new]);
    assert!(!r.status.success() && text(&r.stdout).contains("a run over 2 hours needs"), "{}{}", text(&r.stdout), text(&r.stderr));
    set_eta(&new, "1m");
    // run again, the follower is a fresh run of the original, in a run folder of its own
    let a = text(&fx.job(&["again", &new]).stdout);
    let again = a.split_whitespace().next().unwrap().to_string();
    // `job show` prints the words the user gave; the script the runner starts is the record's `cmd`
    let rec: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fx.state.join("jobs").join(format!("{again}.json"))).unwrap()).unwrap();
    assert_eq!(fx.show(&again)["cmd"], rec["run_cmd"]);
    let cmd = rec["cmd"].as_str().unwrap().to_string();
    assert!(cmd.contains("\"J=$JOB_ID; \"") && !cmd.contains(&format!("J={id}")), "{cmd}");
    let _ = fx.job(&["stop", &again]);
    // a job that is not a cluster job is refused by name
    let (_, here) = fx.run(&["--wait"], &["true"]);
    let r = fx.job(&["reattach", &here]);
    assert!(!r.status.success() && text(&r.stderr).contains("is not a cluster job"), "{}", text(&r.stderr));
}

/// The processes (not zombies) in the session of `leader`, as `ps` sees them.
#[cfg(target_os = "linux")]
fn session(leader: &str) -> Vec<u32> {
    let o = Command::new("ps").args(["-s", leader, "-o", "pid=,stat="]).output().unwrap();
    text(&o.stdout).lines().filter_map(|l| l.trim().split_once(' ')).filter(|(_, s)| !s.trim().starts_with('Z')).map(|(p, _)| p.parse().unwrap()).collect()
}

/// Running (not gone, not a zombie).
#[cfg(target_os = "linux")]
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.rsplit_once(')').unwrap().1.trim_start().starts_with('Z'))
}

/// An `--on` job whose run has written `$HOME/<file>` on the machine; its id and the pid that file holds.
#[cfg(target_os = "linux")]
fn started(fx: &mut Fx, script: &str, file: &str) -> (String, u32) {
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &[script]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    for _ in 0..240 {
        // fallback: the file is not there yet, or not yet whole
        if let Some(pid) = std::fs::read_to_string(fx.remote.join(file)).ok().and_then(|t| t.trim().parse().ok()) {
            return (id, pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the run never wrote {file}: {}", text(&fx.job(&["logs", &id]).stdout));
}

/// 26 Dec 2026: a run whose processes left its process group (`timeout`, `setsid`) lived on after a stop that said it was stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_stop_ends_a_child_that_left_the_group_and_ignores_term() {
    let mut fx = Fx::new("stubborn");
    let (id, pid) = started(&mut fx, "setsid bash -c 'trap \"\" TERM; echo $$ > \"$HOME/stubborn\"; exec sleep 60' & wait", "stubborn");
    let o = fx.job(&["stop", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    fx.wait_state(&id, "stopped");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(!running(pid), "the child (pid {pid}) outlived the stop: {log}");
    let mark = format!("JOB_RUN_ID={id}");
    let marked: Vec<String> = std::fs::read_dir("/proc").unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|p| std::fs::read(format!("/proc/{p}/environ")).is_ok_and(|e| e.split(|b| *b == 0).any(|v| v == mark.as_bytes()))).collect();
    assert!(marked.is_empty(), "processes of the run left: {marked:?}");
    assert!(log.contains("### stopping the run on node1: ended") && log.contains("none is left"), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_stop_that_leaves_processes_fails_with_their_number_and_the_command_that_ends_them() {
    let mut fx = Fx::new("unkillable");
    let (id, _) = started(&mut fx, "echo $$ > \"$HOME/up\"; sleep 60; true", "up");
    let leader = std::fs::read_to_string(fx.remote.join("w/proj/.job").join(&id).join("pid")).unwrap().trim().to_string();
    let run = session(&leader);
    assert!(run.len() >= 2, "{run:?}");
    // the machine's `kill` does nothing: the stand-in for a process that no signal ends
    std::fs::write(fx.remote.join("unkillable"), "").unwrap();
    let o = fx.job(&["stop", &id]);
    let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(!o.status.success(), "{said}");
    let s = fx.wait_state(&id, "failed");
    let note = s["note"].as_str().unwrap();
    assert!(note.contains(&format!("{} processes of the run are still alive on node1", run.len())), "{note}");
    assert!(said.contains("still alive on node1") && !said.contains("was stopped"), "{said}");
    let by_hand = note.split('`').nth(1).unwrap();
    assert!(by_hand.starts_with("ssh ") && by_hand.contains(" kill -KILL "), "{note}");
    for p in &run {
        assert!(by_hand.split(' ').any(|w| w == p.to_string()), "pid {p} not in {by_hand}");
    }
    std::fs::remove_file(fx.remote.join("unkillable")).unwrap();
    // the local job's end also ends what is left of its stand-in machine, so some may be gone already
    Command::new("bash").args(["-c", by_hand]).env("PATH", format!("{}:{}", fx.bin.display(), std::env::var("PATH").unwrap())).output().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(run.iter().all(|p| !running(*p)), "{run:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_stop_that_cannot_ask_the_machine_fails_and_says_the_run_may_go_on() {
    let mut fx = Fx::new("nolink");
    let (id, pid) = started(&mut fx, "echo $$ > \"$HOME/up\"; exec sleep 60", "up");
    std::fs::write(fx.remote.join("no_link"), "").unwrap();
    let o = fx.job(&["stop", &id]);
    assert!(!o.status.success(), "{}", text(&o.stdout));
    let note = fx.wait_state(&id, "failed")["note"].as_str().unwrap().to_string();
    assert!(note.contains("may still be going on node1") && note.contains("No route to host") && note.contains(&format!("JOB_RUN_ID={id}")), "{note}");
    Command::new("kill").args(["-KILL", &pid.to_string()]).output().unwrap();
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
    assert!(log.contains("### stopping the run on node1: ended"), "{log}");
    for _ in 0..50 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the run on the machine (pid {pid}) is still going after the stop");
}

/// What a job prints of the environment pixi gave it: the folder and the lock it holds.
#[cfg(target_os = "linux")]
const ENV_LOCK: &str = "echo \"env=$PIXI_ENV lock=$(cat \"$PIXI_ENV/installed_lock\")\"";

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

    /// The environment folder of job `id`: the one its code folder lies in.
    fn env_of(&self, id: &str) -> PathBuf {
        let code = self.show(id)["code_dir"].as_str().unwrap().to_string();
        Path::new(&code).parent().unwrap().parent().unwrap().to_path_buf()
    }

    fn installs(&self) -> Vec<String> {
        // fallback: no file means no install has run
        std::fs::read_to_string(self.remote.join("installs")).map_or(Vec::new(), |t| t.lines().map(String::from).collect())
    }

    /// What the run of job `id` printed on the machine: its log from the environment check on (the log's head holds the command's text).
    fn log(&self, id: &str) -> String {
        let all = text(&self.job(&["logs", id]).stdout);
        match all.find("\n### environment: /") {
            Some(at) => all[at..].to_string(),
            None => all,
        }
    }

    fn wait_log(&self, id: &str, want: &str) -> String {
        for _ in 0..240 {
            let log = self.log(id);
            if log.contains(want) {
                return log;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("the log of {id} never held {want:?}:\n{}", self.log(id));
    }

    fn wait_file(&self, p: &Path) {
        for _ in 0..240 {
            if p.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("{} never appeared", p.display());
    }
}

/// Every file under `dir` with its size, mode and content or link target: equal before and after means nothing there was changed.
#[cfg(target_os = "linux")]
fn listing(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                out.push(format!("{} -> {}", p.display(), std::fs::read_link(&p).unwrap().display()));
            } else if meta.is_dir() {
                out.push(format!("{}/ {:o}", p.display(), meta.permissions().mode()));
                todo.push(p);
            } else {
                out.push(format!("{} {:o} {:?}", p.display(), meta.permissions().mode(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

// The fault of 25 Dec 2026, and finding 1 of its fix's review: while a job runs, starts with another lock and with another manifest,
// one of whose scripts calls plain `pixi run` in the code folder, leave the running job's environment as it was, file for file.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn starts_with_another_lock_or_manifest_leave_a_running_jobs_environment_as_it_was() {
    let mut fx = Fx::new("twolocks");
    let gate = fx.out.join("a_may_end");
    let script = format!("{ENV_LOCK}; while [ ! -e {} ]; do sleep 0.1; done; {ENV_LOCK}", gate.display());
    let (o, a) = fx.run(&["--on", "node1"], &[&script]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    fx.wait_log(&a, "lock=lock one");
    let env_a = fx.env_of(&a);
    let (before, old_before) = (listing(&env_a.join(".pixi")), listing(&fx.remote.join("shared_env")));
    // a job's own pixi calls: plain, in the code folder and below it, and by the environment's manifest
    let nested = format!("cd \"$JOB_CODE\" && pixi run {ENV_LOCK} && mkdir -p sub && cd sub && pixi run {ENV_LOCK} && pixi run --manifest-path \"$JOB_ENV/pixi.toml\" {ENV_LOCK}");
    let two = fx.push("pixi.lock", "lock two\n");
    let (o, b) = fx.run(&["--on", "node1", "--share", "--wait"], &[&nested]);
    assert!(o.status.success(), "{}{}\n{}", text(&o.stdout), text(&o.stderr), fx.log(&b));
    let env_b = fx.env_of(&b);
    assert_eq!(fx.log(&b).matches(&format!("env={}/.pixi/envs/default lock=lock two", env_b.display())).count(), 3, "each pixi call of the job gets the job's environment:\n{}", fx.log(&b));
    assert!(text(&o.stderr).contains(env_b.to_str().unwrap()), "the start names the environment folder: {}", text(&o.stderr));
    // the manifest alone changes: an environment of its own too, and the job's plain pixi call installs nothing
    fx.push("pixi.toml", "[workspace]\nname = \"one\"\n[dependencies]\nmore = \"*\"\n");
    let (o, c) = fx.run(&["--on", "node1", "--share", "--wait"], &[&nested]);
    assert!(o.status.success(), "{}{}\n{}", text(&o.stdout), text(&o.stderr), fx.log(&c));
    let env_c = fx.env_of(&c);
    assert!(env_a != env_b && env_b != env_c && env_a != env_c, "{env_a:?} {env_b:?} {env_c:?}");
    assert_eq!(fx.installs().len(), 3, "one install per environment, none by a job's own pixi call: {:?}", fx.installs());
    assert_eq!(listing(&env_a.join(".pixi")), before, "a's environment changed while it ran");
    std::fs::create_dir_all(&fx.out).unwrap();
    std::fs::write(&gate, "").unwrap();
    fx.wait_state(&a, "done");
    let log = fx.log(&a);
    assert_eq!(log.matches(&format!("env={}/.pixi/envs/default lock=lock one", env_a.display())).count(), 2, "{log}");
    assert_eq!(listing(&env_a.join(".pixi")), before);
    assert_eq!(listing(&fx.remote.join("shared_env")), old_before, "the old layout's environment is untouched");
    let _ = two;
}

// Findings 2 and 3: an old environment taken over failed every run ("environment directory has moved"), an incomplete one counted
// as ready, and with none `--no-install` ran the command with the system's tools.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn an_unchanged_lock_beside_an_old_layout_folder_gets_a_whole_environment_of_its_own_and_runs_in_it() {
    let mut fx = Fx::new("oldlayout");
    let old = listing(&fx.remote.join("w/h_base"));
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}\n{}", text(&o.stdout), text(&o.stderr), fx.log(&a));
    let env = fx.env_of(&a);
    let log = fx.log(&a);
    assert!(log.contains(&format!("env={}/.pixi/envs/default lock=lock one", env.display())), "{log}");
    assert!(log.contains(&format!("### environment ready: {}", env.display())), "the run says which environment it uses:\n{log}");
    assert!(env.join(".pixi").is_dir() && !std::fs::symlink_metadata(env.join(".pixi")).unwrap().file_type().is_symlink(), "its own, not a link to the old one");
    assert_eq!(listing(&fx.remote.join("w/h_base")), old, "the old folder is untouched");
    // an environment folder marked ready that holds no environment: refused, not run with the system's tools
    let (o, held) = fx.run(&["--on", "node1", "--hold"], &["echo ran with $(command -v cat)"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(env.join(".pixi"), env.join(".pixi.away")).unwrap();
    let _ = fx.job(&["start", &held]);
    fx.wait_state(&held, "failed");
    let log = fx.log(&held);
    assert!(log.contains("is marked ready but holds no default environment") && !log.contains("ran with"), "{log}");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn equal_environment_files_share_one_environment_and_nothing_is_installed_again() {
    let mut fx = Fx::new("samelock");
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(text(&o.stderr).contains("not installed yet: the run installs it from pixi.lock"), "{}", text(&o.stderr));
    fx.push("run.py", "print(2)\n");
    let (o, b) = fx.run(&["--on", "node1", "--wait"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_ne!(fx.show(&a)["code_dir"], fx.show(&b)["code_dir"]);
    assert_eq!(fx.env_of(&a), fx.env_of(&b));
    assert_eq!(fx.installs().len(), 1, "{:?}", fx.installs());
    assert!(text(&o.stderr).contains("installed before, reused"), "{}", text(&o.stderr));
}

// Findings 6 and 7, and the read-only environment: the install runs under nice, covers every environment of the lock, and leaves
// nothing a later process could write to.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn the_install_is_niced_covers_every_environment_and_ends_read_only() {
    let mut fx = Fx::new("whole");
    let script = "echo \"jobnice=$(nice)\"; pixi run -e extra bash -c 'echo \"extra=$PIXI_ENV $(cat \"$PIXI_ENV/installed_lock\")\"'; echo more > \"$JOB_ENV/.pixi/envs/default/new_file\" || echo could-not-write; rm -f \"$JOB_ENV/.pixi/envs/default/installed_lock\" || echo could-not-write; echo x >> \"$JOB_ENV/pixi.lock\" || echo could-not-write; echo x > \"$JOB_ENV/stray\" || echo could-not-write";
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &[script]);
    assert!(o.status.success(), "{}{}\n{}", text(&o.stdout), text(&o.stderr), fx.log(&a));
    let env = fx.env_of(&a);
    let log = fx.log(&a);
    // here the machine is this PC, where the job already runs niced: the install's level is the command's, 5 above the runner's
    let nice = log.lines().find_map(|l| l.strip_prefix("jobnice=")).expect("the job's nice level").to_string();
    assert_ne!(nice, "0");
    assert_eq!(fx.installs(), [format!("{} nice={nice}", env.display())], "the install ran once, at the job's nice level");
    assert!(log.contains(&format!("extra={}/.pixi/envs/extra lock one", env.display())), "a named environment is installed too:\n{log}");
    assert_eq!(log.lines().filter(|l| *l == "could-not-write").count(), 4, "nothing can be added to, taken from or changed in the environment folder:\n{log}");
    assert_eq!(std::fs::read_to_string(env.join(".pixi/envs/default/installed_lock")).unwrap(), "lock one\n");
    assert!(env.join(".ready").exists() && !env.join(".installing").exists());
    // pixi may link one file into several environments: a file's own mode is left alone (`made_by` is one the stand-in writes),
    // the folders are what is read-only
    let mode = |p: &str| std::fs::metadata(env.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(".pixi/envs/default/conda-meta") & 0o222, mode(".pixi/envs/default") & 0o222, mode(".") & 0o222), (0, 0, 0));
}

// Finding 5, first half: a failed install says why (pixi's own words), leaves no lock behind, and the next start installs.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn two_starts_with_a_new_lock_install_it_once_and_a_failed_install_fails_loudly_and_is_retried() {
    let mut fx = Fx::new("together");
    fx.push("pixi.lock", "lock two\n");
    std::fs::write(fx.remote.join("install_fails"), "").unwrap();
    let (o, bad) = fx.run(&["--on", "node1", "--wait"], &["echo ran"]);
    assert!(!o.status.success());
    let log = fx.log(&bad);
    assert!(log.contains("No space left on device") && log.contains("environment: refused: pixi install failed in") && !log.contains("\nran\n"), "{log}");
    assert!(!fx.env_of(&bad).join(".installing").exists(), "a failed install gives its lock back");
    std::fs::rename(fx.remote.join("install_fails"), fx.remote.join("install_fails.off")).unwrap();
    let (_, a) = fx.run(&["--on", "node1", "--share", "--retry"], &[ENV_LOCK]);
    let (_, b) = fx.run(&["--on", "node1", "--share", "--retry"], &[ENV_LOCK]);
    for id in [&a, &b] {
        fx.wait_state(id, "done");
        assert!(fx.log(id).contains("lock=lock two"), "{}", fx.log(id));
    }
    assert_eq!(fx.installs().len(), 1, "{:?}", fx.installs());
    assert!(fx.log(&a).contains("waiting: another run is installing") || fx.log(&b).contains("waiting: another run is installing") || fx.log(&b).contains("environment ready"));
}

// Finding 5, second half: a killed install left its lock, and every later start waited 30 minutes and was then refused.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_killed_install_is_taken_over_by_the_next_start_which_installs_afresh() {
    let mut fx = Fx::new("killed");
    std::fs::write(fx.remote.join("install_hangs"), "").unwrap();
    let (_, a) = fx.run(&["--on", "node1", "--share"], &["echo ran"]);
    fx.wait_file(&fx.remote.join("install_hanging"));
    let env = fx.env_of(&a);
    let (_, b) = fx.run(&["--on", "node1", "--share"], &[ENV_LOCK]);
    fx.wait_log(&b, "### waiting: another run is installing this environment");
    // kill the install's shell and nothing else, as the kernel's memory killer might: its beat stops what is left of the install
    assert!(Command::new("pkill").args(["-KILL", "-f", &format!("job-env {}", env.display())]).status().unwrap().success(), "no install to kill");
    std::fs::rename(fx.remote.join("install_hangs"), fx.remote.join("install_hangs.off")).unwrap();
    fx.wait_state(&a, "failed");
    let log_a = fx.log(&a);
    assert!(log_a.contains("environment: refused: the install of") && !log_a.contains("\nran\n"), "{log_a}");
    fx.wait_state(&b, "done");
    let log_b = fx.log(&b);
    assert!(log_b.contains("### taking over the install lock") && log_b.contains("is left on this machine"), "{log_b}");
    assert!(log_b.contains("### removing what an install that did not finish left"), "{log_b}");
    assert!(log_b.contains(&format!("env={}/.pixi/envs/default lock=lock one", env.display())), "{log_b}");
    assert!(!env.join(".pixi/envs/default/half_written").exists() && !env.join(".installing").exists());
    assert!(std::fs::read_dir(&env).unwrap().all(|e| !e.unwrap().file_name().to_str().unwrap().starts_with(".stale")), "no stale lock is left");
}

// Finding 5: a lock left by another machine on the shared disk (its process cannot be looked at from here) is taken over once its
// beat has stood still; and a folder that cannot be written to is refused with the system's words, not "another run is installing".
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_dead_lock_of_another_machine_is_taken_over_and_an_unwritable_folder_is_refused_by_cause() {
    let mut fx = Fx::new("farlock");
    let (o, held) = fx.run(&["--on", "node1", "--hold"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let env = fx.env_of(&held);
    std::fs::create_dir(env.join(".installing")).unwrap();
    std::fs::write(env.join(".installing/owner"), "another-machine 4242 7\n").unwrap();
    let _ = fx.job(&["start", &held]);
    fx.wait_state(&held, "done");
    let log = fx.log(&held);
    assert!(log.contains("waiting: another run is installing this environment (another-machine 4242 7)"), "{log}");
    assert!(log.contains("### taking over the install lock") && log.contains("has shown no sign of life"), "{log}");
    assert!(log.contains("lock=lock one"), "{log}");
    // a folder nothing can be written to
    fx.push("pixi.lock", "lock two\n");
    let (o, held) = fx.run(&["--on", "node1", "--hold"], &["echo ran"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let env = fx.env_of(&held);
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _ = fx.job(&["start", &held]);
    fx.wait_state(&held, "failed");
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = fx.log(&held);
    assert!(log.contains("environment: refused: cannot write to") && log.contains("Permission denied") && !log.contains("another run is installing") && !log.contains("\nran\n"), "{log}");
}

// The review of the second build: a lock whose owner's process number is by now another live program of this machine (after a
// restart) was waited on for ever; a manifest above the folder a run starts in was what the job's plain pixi calls used.
// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_silent_lock_of_a_live_process_number_is_taken_over_and_a_manifest_above_the_start_folder_is_refused() {
    let mut fx = Fx::new("pidreuse");
    let (o, held) = fx.run(&["--on", "node1", "--hold"], &[ENV_LOCK]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let env = fx.env_of(&held);
    let host = sh(&fx.repo, "hostname", &[]);
    // a process group that lives through the test and is no install: this test's own
    let group = sh(&fx.repo, "bash", &["-c", "ps -o pgid= -p $PPID"]).trim().to_string();
    std::fs::create_dir(env.join(".installing")).unwrap();
    std::fs::write(env.join(".installing/owner"), format!("{host} {group} 3\n")).unwrap();
    let _ = fx.job(&["start", &held]);
    fx.wait_state(&held, "done");
    let log = fx.log(&held);
    assert!(log.contains("### taking over the install lock") && log.contains("has shown no sign of life") && log.contains("lock=lock one"), "{log}");
    // a manifest above the folder the run starts in: a plain pixi call of the job there would use it
    std::fs::write(fx.remote.join("w/pixi.toml"), "[workspace]\nname = \"stray\"\n").unwrap();
    let (o, stray) = fx.run(&["--on", "node1", "--wait"], &["echo ran"]);
    let log = fx.log(&stray);
    assert!(!o.status.success() && log.contains("w holds a pixi manifest") && !log.lines().any(|l| l == "ran"), "{log}");
}

// The review of the second build: the newest code folder under the root was copied from, whichever repo it belonged to.
#[cfg(target_os = "linux")]
#[test]
fn another_repos_code_folder_under_the_same_root_is_not_copied_from() {
    let mut fx = Fx::new("otherrepo");
    let other = fx.remote.join("w/env_0123456789ab/code/h_feedbee");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join(".job_commit"), "feedbeefeedbeefeedbeefeedbeefeedbeefeedbee\n").unwrap();
    std::fs::write(other.join("only_theirs.py"), "x\n").unwrap();
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &["ls \"$JOB_CODE\""]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let log = fx.log(&a);
    assert!(log.lines().any(|l| l == "data.bin") && !log.contains("only_theirs.py"), "the older folder of this repo is the one copied from:\n{log}");
    assert!(text(&o.stderr).contains("w/h_base and commit"), "{}", text(&o.stderr));
}

// Refusals before anything is sent to the machine: a pixi task as the command, a package installed from a path (finding 4).
#[cfg(target_os = "linux")]
#[test]
fn a_pixi_task_and_a_package_from_a_path_are_refused_before_anything_is_sent() {
    let mut fx = Fx::new("refuse2");
    let (o, _) = fx.run(&["--on", "node1"], &["fit", "--fast"]);
    assert!(!o.status.success() && text(&o.stderr).contains("\"fit\" is a task of pixi.toml"), "{}", text(&o.stderr));
    let (o, _) = fx.run(&["--on", "node1"], &["-e", "default", "fit"]);
    assert!(!o.status.success() && text(&o.stderr).contains("\"fit\" is a task of pixi.toml"), "{}", text(&o.stderr));
    fx.push("pixi.lock", "packages:\n- pypi: ./\n  name: mine\n  editable: true\n");
    let (o, _) = fx.run(&["--on", "node1"], &["true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("installs a package from the path \"./\""), "{}", text(&o.stderr));
    fx.push("pixi.lock", "lock one\n");
    std::fs::create_dir(fx.repo.join("sub")).unwrap();
    fx.push("sub/pixi.toml", "[workspace]\nname = \"sub\"\n");
    let (o, _) = fx.run(&["--on", "node1"], &["true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("holds a second pixi manifest, sub/pixi.toml"), "{}", text(&o.stderr));
    sh(&fx.repo, "git", &["rm", "-q", "sub/pixi.toml"]);
    fx.push("pixi.toml", "[workspace]\nname = \"one\"\n[activation]\nscripts = [\"setup.sh\"]\n");
    let (o, _) = fx.run(&["--on", "node1"], &["true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("activation script \"setup.sh\" would be missing there"), "{}", text(&o.stderr));
    assert_eq!(std::fs::read_dir(fx.remote.join("w")).unwrap().count(), 1, "nothing was made on the machine");
}

// A project's activation script that only sets up a clone (a git hook) refused every run of it.
#[cfg(target_os = "linux")]
#[test]
fn an_activation_script_of_the_commit_goes_to_the_environment_folder_and_one_that_cannot_is_refused() {
    let mut fx = Fx::new("activation");
    let manifest = |script: &str| format!("[workspace]\nname = \"one\"\n[activation]\nscripts = [{script:?}]\n");
    let hook = "[ -e \"$PIXI_PROJECT_ROOT/.git\" ] && git -C \"$PIXI_PROJECT_ROOT\" config core.hooksPath tools/hooks || true\n";
    std::fs::create_dir_all(fx.repo.join("tools/hooks")).unwrap();
    std::fs::write(fx.repo.join("tools/hooks/activate.sh"), hook).unwrap();
    fx.push("pixi.toml", &manifest("tools/hooks/activate.sh"));
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let env = fx.env_of(&id);
    assert_eq!(std::fs::read_to_string(env.join("tools/hooks/activate.sh")).unwrap(), hook);
    // a changed script is another environment: the first one is not rewritten under a running job
    fx.push("tools/hooks/activate.sh", "true\n");
    let (o, second) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_ne!(fx.env_of(&second), env);
    let made = std::fs::read_dir(fx.remote.join("w")).unwrap().count();
    // outside the project, and a script that takes a path or another file from the project's folder
    let refused = [
        ("../outside.sh", "outside the project"),
        ("/etc/profile", "outside the project"),
        ("missing.sh", "holds no such file"),
    ];
    for (script, cause) in refused {
        fx.push("pixi.toml", &manifest(script));
        let (o, _) = fx.run(&["--on", "node1"], &["true"]);
        let e = text(&o.stderr);
        assert!(!o.status.success() && e.contains(&format!("activation script {script:?}")) && e.contains(cause), "{script}: {e}");
    }
    for (body, cause) in [("export PYTHONPATH=\"$PIXI_PROJECT_ROOT/src\"\n", "sets PYTHONPATH from the project's folder"), ("cd x && . ./more.sh\n", "reads another file")] {
        fx.push("tools/hooks/activate.sh", body);
        fx.push("pixi.toml", &format!("{}# {cause}\n", manifest("tools/hooks/activate.sh")));
        let (o, _) = fx.run(&["--on", "node1"], &["true"]);
        let e = text(&o.stderr);
        assert!(!o.status.success() && e.contains(cause), "{body}: {e}");
    }
    assert_eq!(std::fs::read_dir(fx.remote.join("w")).unwrap().count(), made, "nothing was made on the machine for a refused run");
}

// What is built by hand: the machine's `env_build` runs once in the new environment, inside it, and a failed build fails the run.
#[cfg(target_os = "linux")]
#[test]
fn env_build_runs_once_in_the_new_environment_and_a_failed_build_is_loud() {
    let mut fx = Fx::new("build");
    let base = std::fs::read_to_string(&fx.cfg).unwrap();
    let build = "cat kernels/src.txt > \\\"$PIXI_ENV/built_kernel\\\" && echo \\\"built in $PWD nice=$(nice)\\\"";
    std::fs::write(&fx.cfg, format!("{base}env_files = [\"pixi.toml\", \"pixi.lock\", \"kernels\"]\nenv_build = \"{build}\"\n")).unwrap();
    std::fs::create_dir_all(fx.repo.join("kernels")).unwrap();
    fx.push("kernels/src.txt", "kernel one\n");
    let script = "cat \"$PIXI_ENV/built_kernel\"";
    let (o, a) = fx.run(&["--on", "node1", "--wait"], &[script]);
    assert!(o.status.success(), "{}{}\n{}", text(&o.stdout), text(&o.stderr), fx.log(&a));
    let env = fx.env_of(&a);
    let log = fx.log(&a);
    assert!(log.contains(&format!("built in {} nice=", env.display())) && !log.contains("nice=0") && log.contains("\nkernel one\n"), "{log}");
    fx.push("run.py", "print(2)\n");
    let (o, b) = fx.run(&["--on", "node1", "--wait"], &[script]);
    assert!(o.status.success() && !fx.log(&b).contains("built in"), "the build runs once: {}", fx.log(&b));
    // a build that fails
    std::fs::write(&fx.cfg, format!("{base}env_files = [\"pixi.toml\", \"pixi.lock\", \"kernels\"]\nenv_build = \"echo no compiler; exit 4\"\n")).unwrap();
    let (o, c) = fx.run(&["--on", "node1", "--wait"], &["echo ran"]);
    let log = fx.log(&c);
    assert!(!o.status.success() && log.contains("the machine's env_build failed in") && log.contains("(exit 4)") && !log.contains("\nran\n"), "{log}");
    assert!(!fx.env_of(&c).join(".ready").exists());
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

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn an_on_job_passes_this_pcs_disk_floor_and_a_local_job_does_not() {
    let mut fx = Fx::new("onfloor");
    let free = fx.state.parent().unwrap().join("free");
    std::fs::write(&free, "9G").unwrap();
    fx.env = vec![("JOBRS_TEST_FREE", free.display().to_string()), ("JOB_DISK_FLOOR", "15G".into())];
    let (o, _) = fx.run(&[], &["true"]);
    let want = "job run: refused: the test disk has 9.0G free, under the disk floor of 15.0G (config key disk_floor): free space, or add --force-disk for this one job.\n";
    assert_eq!((o.status.code(), text(&o.stderr).as_str()), (Some(1), want), "{}", text(&o.stdout));
    // run
    let (o, id) = fx.run(&["--on", "node1", "--wait"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    // held, then start
    let (o, held) = fx.run(&["--on", "node1", "--hold"], &["true"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = fx.job(&["start", &held]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    fx.wait_state(&held, "done");
    // again, then start
    let o = fx.job(&["again", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let again = text(&o.stdout).split_whitespace().find(|w| w.len() == 16 && *w != id).expect("the new id").to_string();
    fx.ids.push(again.clone());
    let o = fx.job(&["start", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    fx.wait_state(&again, "done");
}

// ---------------------------------------------------------------- a dropped link (27 Dec 2026: 21 cluster records failed with exit 255)

/// A stand-in `ssh` whose link can drop: while `$HOME/no_link` exists every call, the one that is open too, ends with 255 as ssh
/// does (the detached run on the machine goes on); while `$HOME/refuse_run` exists the call that would start the run ends with 255
/// before the machine sees it.
#[cfg(target_os = "linux")]
const DROPPABLE_SSH: &str = r####"#!/bin/bash
opts=; while [ "$1" = -o ]; do opts="$opts $2"; shift 2; done
export HOME="$(cat "$(dirname "$0")/homes/$1")"; shift
lost() { echo 'ssh: connect to host: No route to host' >&2; exit 255; }
dropped() { echo 'client_loop: send disconnect: Broken pipe' >&2; exit 255; }
[ ! -e "$HOME/no_link" ] || lost
[ ! -e "$HOME/no_fetch" ] || case "$*" in "rsync "*) lost ;; esac
# what a call that follows the run may meet, and what the call that starts it may meet
id=$(printf %s "$*" | sed -n 's/^J=\([0-9a-f-]*\); JOB_FOLLOW_ONLY=1;.*/\1/p')
if [ -n "$id" ]; then
    # a machine that is slow to answer a follower
    [ ! -e "$HOME/slow_reach" ] || sleep 4
    [ ! -e "$HOME/drop_reached" ] || { echo "### job-link $id reached" >&2; exit 255; }
    [ ! -e "$HOME/hang_reached" ] || { echo "### job-link $id reached" >&2; exec sleep 1000; }
    # ssh has ended and its output is still coming, for longer than the 5 s a silent pipe is given
    [ ! -e "$HOME/slow_tail" ] || { printf '### job-link %s %s\n' "$id" reached "$id" running >&2; (for i in $(seq 16); do sleep 0.5; echo "slow $i"; done; echo "### job-link $id exit 0" >&2) & exit 0; }
elif [ -e "$HOME/drop_start" ]; then
    case "$*" in *"setsid nohup"*) bash -c "$*" > /dev/null 2>&1 < /dev/null & sleep 1; dropped ;; esac
elif [ -e "$HOME/start_unanswered" ]; then
    case "$*" in *"setsid nohup"*) dropped ;; esac
fi
[ -z "$id" ] || [ ! -e "$HOME/start_unanswered" ] || dropped
case "$*" in *"setsid nohup"*) echo "$opts" >> "$HOME/run_opts"; [ -n "$(printf %s "$*" | grep -F "JOB_FOLLOW_ONLY=1;")" ] || [ ! -e "$HOME/refuse_run" ] || lost ;; *) exec bash -c "$*" ;; esac
# a call that never answers
[ ! -e "$HOME/hang" ] || exec sleep 1000
setsid bash -c "$*" & p=$!
trap 'kill -KILL -- -$p 2>/dev/null; exit 143' TERM INT
while kill -0 $p 2>/dev/null; do
    [ ! -e "$HOME/no_link" ] || { kill -KILL -- -$p; dropped; }
    sleep 0.05
done
wait $p; c=$?
# the link breaks after the run's last line arrived, before ssh returns its status
[ ! -e "$HOME/late_drop" ] || dropped
exit $c
"####;

#[cfg(target_os = "linux")]
impl Fx {
    /// A fixture with [`DROPPABLE_SSH`], an attempt to reattach every 0.3 s and the given `link_lost_for`.
    fn droppable(name: &str, lost_for: &str) -> Fx {
        let mut fx = Fx::new(name);
        let bin = fx.state.parent().unwrap().join("droppable");
        std::fs::create_dir_all(bin.join("homes")).unwrap();
        for h in std::fs::read_dir(fx.bin.join("homes")).unwrap() {
            let h = h.unwrap();
            std::fs::copy(h.path(), bin.join("homes").join(h.file_name())).unwrap();
        }
        job::core::exe::write_exe(&bin.join("ssh"), DROPPABLE_SSH, 0o755).unwrap();
        fx.bin = bin;
        fx.env = vec![("JOBRS_TEST_LINK_RETRY", "0.3".into()), ("JOB_LINK_LOST_FOR", lost_for.into())];
        fx
    }

    fn logs(&self, id: &str) -> String {
        text(&self.job(&["logs", id]).stdout)
    }

    /// An `--on` job that says `up`, waits for `$HOME/go` on the machine, then runs `rest`; returns once `up` is in its log here.
    fn held_run(&mut self, extra: &[&str], rest: &str) -> String {
        let script = format!("echo $$ > \"$HOME/run_pid\"; echo up; until [ -e \"$HOME/go\" ]; do sleep 0.05; done; {rest}");
        let mut a = vec!["--on", "node1", "--project", "proj"];
        a.extend_from_slice(extra);
        let (o, id) = self.run(&a, &[&script]);
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        self.wait_log(&id, "\nup\n");
        id
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.remote.join(name), "").unwrap();
    }

    fn link_up(&self) {
        std::fs::remove_file(self.remote.join("no_link")).unwrap();
    }

    fn finish_unseen(&self, id: &str) {
        self.touch("go");
        self.wait_file(&self.remote.join("w/proj/.job").join(id).join("exit"));
    }

    /// Kill the run of `id` on the machine, its wrapper shell too (`pid` in its run folder leads a session of its own), and wait
    /// until nothing of it is left. The wrapper writes `exit` there after its command ends, a killed one too: killing the command
    /// alone leaves a writer in a folder the test is about to remove.
    fn end_run(&self, id: &str) {
        let dir = self.remote.join("w/proj/.job").join(id);
        let leader = std::fs::read_to_string(dir.join("pid")).unwrap().trim().to_string();
        let o = Command::new("kill").args(["-KILL", "--", &format!("-{leader}")]).output().unwrap();
        assert!(o.status.success(), "kill -{leader}: {}", text(&o.stderr));
        for _ in 0..800 {
            if session(&leader).is_empty() {
                assert!(!dir.join("exit").exists(), "the run's wrapper lived on and wrote its exit code");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the run of {id} is still there after kill -KILL: {:?}", session(&leader));
    }
}

#[cfg(target_os = "linux")]
fn events(s: &serde_json::Value) -> Vec<&str> {
    s["link"]["events"].as_array().map(|a| a.iter().filter_map(|e| e["what"].as_str()).collect()).unwrap_or_default()
}

#[cfg(target_os = "linux")]
#[test]
fn a_dropped_link_reads_link_lost_holds_dependants_and_reattaches_to_the_exit_code() {
    let mut fx = Fx::droppable("linklost", "1h");
    let id = fx.held_run(&[], "echo second; exit 3");
    let (o, dep) = fx.run(&["--after", &id], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let (o, queued) = fx.run(&["--on", "node1", "--project", "proj"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    fx.touch("no_link");
    let s = fx.wait_state(&id, "link-lost");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let s2 = fx.show(&id);
    assert_eq!(s2["state"], "link-lost", "{s2}");
    assert!(s["link"]["dropped_at"].as_f64().unwrap() > 1.7e9, "{s}");
    assert!(s2["link"]["attempts"].as_u64().unwrap() >= 2, "{s2}");
    assert_eq!(fx.show(&dep)["state"], "waiting", "the dependant waits");
    assert_eq!(fx.show(&queued)["state"], "waiting", "the machine is still taken");
    let ls = text(&fx.job(&["ls"]).stdout);
    let line = ls.lines().find(|l| l.contains(&id)).unwrap();
    assert!(line.contains("link-lost") && line.contains("[link lost since "), "{ls}");
    let listed: serde_json::Value = serde_json::from_slice(&fx.job(&["ls", "--json"]).stdout).unwrap();
    let row = listed.as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).unwrap();
    assert_eq!((row["state"].as_str(), row["has_ended"].as_bool()), (Some("link-lost"), Some(false)), "{row}");
    fx.link_up();
    fx.wait_state(&id, "running");
    fx.touch("go");
    let s = fx.wait_state(&id, "failed");
    assert_eq!(s["exit"], 3, "{s}");
    assert_eq!(events(&s), ["dropped", "reattached", "ended"], "{s}");
    let log = fx.logs(&id);
    assert!(log.contains("following the run already started") && log.lines().filter(|l| *l == "up" || *l == "second").eq(["up", "second"]), "{log}");
    assert!(log.contains("reattach attempt 1 to node1: no answer"), "{log}");
    fx.wait_state(&dep, "skipped");
    fx.wait_state(&queued, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_that_ended_while_the_link_was_down_ends_done_with_its_log_and_files() {
    let mut fx = Fx::droppable("linkended", "1h");
    let out = fx.out.display().to_string();
    let id = fx.held_run(&["--fetch", "r*.txt", "--fetch-to", &out], "mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\"; echo finished");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.finish_unseen(&id);
    assert!(!fx.logs(&id).contains("\nfinished\n"));
    fx.link_up();
    let s = fx.wait_state(&id, "done");
    assert_eq!((s["exit"].as_i64(), s["fetched"].clone()), (Some(0), serde_json::json!(["r1.txt"])), "{s}");
    assert_eq!(events(&s), ["dropped", "ended"], "{s}");
    assert!(fx.logs(&id).contains("\nfinished\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn after_a_link_drop_a_run_gone_from_the_machine_fails_as_not_found_and_is_not_started_again() {
    let mut fx = Fx::droppable("linkgone", "1h");
    let id = fx.held_run(&[], "echo again >> \"$HOME/ran\"");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.end_run(&id);
    std::fs::remove_dir_all(fx.remote.join("w/proj/.job").join(&id)).unwrap();
    fx.touch("go");
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("remote run not found after the link dropped"), "{s}");
    assert_eq!(events(&s), ["dropped", "not-found"], "{s}");
    assert!(!fx.remote.join("ran").exists() && !fx.remote.join("w/proj/.job").join(&id).exists(), "no second run");
}

#[cfg(target_os = "linux")]
#[test]
fn a_link_that_stays_down_past_link_lost_for_fails_with_that_cause() {
    let mut fx = Fx::droppable("linkcap", "2s");
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("link lost for 2s"), "{s}");
    assert_eq!(events(&s), ["dropped", "gave-up"], "{s}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_255_before_the_run_started_or_from_the_run_itself_fails_as_before() {
    let mut fx = Fx::droppable("linknot", "1h");
    fx.touch("refuse_run");
    let (_, id) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["true"]);
    let s = fx.show(&id);
    assert_eq!((s["state"].as_str(), s["exit"].as_i64(), s.get("link")), (Some("failed"), Some(255), None), "{s}");
    std::fs::remove_file(fx.remote.join("refuse_run")).unwrap();
    let (_, id) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["exit 255"]);
    let s = fx.show(&id);
    assert_eq!((s["state"].as_str(), s["exit"].as_i64(), s.get("link")), (Some("failed"), Some(255), None), "{s}");
}

/// The link breaks after the exit line arrived: the run's code is the one the machine gave, and the normal end follows.
#[cfg(target_os = "linux")]
#[test]
fn a_link_that_drops_after_the_exit_line_ends_the_run_as_the_machine_said() {
    let mut fx = Fx::droppable("latedrop", "1h");
    fx.touch("late_drop");
    let out = fx.out.display().to_string();
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--fetch", "r*.txt", "--fetch-to", &out], &["mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\""]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let (_, dep) = fx.run(&["--after", &id], &["true"]);
    let s = fx.wait_state(&id, "done");
    assert_eq!((s["exit"].as_i64(), s["fetched"].clone()), (Some(0), serde_json::json!(["r1.txt"])), "{s}");
    fx.wait_state(&dep, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn an_attempt_that_never_answers_is_ended_and_the_next_one_reattaches() {
    let mut fx = Fx::droppable("linkhang", "1h");
    fx.env.push(("JOBRS_TEST_LINK_REACH", "1".into()));
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("hang");
    fx.link_up();
    std::thread::sleep(std::time::Duration::from_secs(5));
    let s = fx.show(&id);
    assert!(fx.logs(&id).contains("no answer (nothing within"), "{s}");
    std::fs::remove_file(fx.remote.join("hang")).unwrap();
    fx.wait_state(&id, "running");
    fx.touch("go");
    fx.wait_state(&id, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn an_attempt_that_never_answers_does_not_outlast_link_lost_for() {
    let mut fx = Fx::droppable("linkhangcap", "3s");
    fx.env.push(("JOBRS_TEST_LINK_REACH", "1".into()));
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("hang");
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("link lost for 3s"), "{s}");
}

/// A dead link that says nothing must still end ssh with 255: the run's ssh call asks for that, and the config can say how soon.
#[cfg(target_os = "linux")]
#[test]
fn the_ssh_call_of_an_on_job_asks_for_a_dead_link_to_be_noticed() {
    for (env, interval, count) in [(vec![], 15, 8), (vec![("JOB_SSH_ALIVE_INTERVAL", "5".to_string()), ("JOB_SSH_ALIVE_COUNT", "3".to_string())], 5, 3)] {
        let mut fx = Fx::droppable("alive", "1h");
        fx.env.extend(env);
        let (o, _) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["true"]);
        assert!(o.status.success(), "{}", text(&o.stderr));
        let got = std::fs::read_to_string(fx.remote.join("run_opts")).unwrap();
        assert!(got.contains(&format!("ServerAliveInterval={interval} ServerAliveCountMax={count}")), "{got}");
    }
}

/// A node that restarted may have given the run's pid to another process: that one is not followed as the run.
#[cfg(target_os = "linux")]
#[test]
fn a_reused_pid_on_the_machine_is_not_followed_as_the_run() {
    let mut fx = Fx::droppable("linkpid", "1h");
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    let dir = fx.remote.join("w/proj/.job").join(&id);
    let runner = std::fs::read_to_string(dir.join("pid")).unwrap().trim().to_string();
    Command::new("kill").args(["-KILL", "--", &format!("-{runner}")]).output().unwrap();
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    std::fs::write(dir.join("pid"), format!("{}\n", other.id())).unwrap();
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("outcome lost on the node"), "{s}");
    other.kill().unwrap();
    other.wait().unwrap();
}

/// The run ended done and the link died before its files came: the job waits for the link with the exit code it has.
#[cfg(target_os = "linux")]
#[test]
fn a_link_that_drops_at_the_fetch_keeps_the_exit_code_and_fetches_later() {
    let mut fx = Fx::droppable("fetchdrop", "1h");
    fx.touch("late_drop");
    fx.touch("no_fetch");
    let out = fx.out.display().to_string();
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--fetch", "r*.txt", "--fetch-to", &out], &["mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\""]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let (_, dep) = fx.run(&["--after", &id], &["true"]);
    let s = fx.wait_state(&id, "link-lost");
    assert_eq!(s["link"]["run_exit"], 0, "{s}");
    assert_eq!(fx.show(&dep)["state"], "waiting");
    std::fs::remove_file(fx.remote.join("no_fetch")).unwrap();
    let s = fx.wait_state(&id, "done");
    assert_eq!((s["exit"].as_i64(), s["fetched"].clone()), (Some(0), serde_json::json!(["r1.txt"])), "{s}");
    fx.wait_state(&dep, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn a_fetch_the_link_never_allows_ends_with_the_runs_exit_code_and_says_how_to_fetch() {
    let mut fx = Fx::droppable("fetchcap", "2s");
    fx.touch("no_fetch");
    let out = fx.out.display().to_string();
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--fetch", "r*.txt", "--fetch-to", &out], &["mkdir -p \"$JOB_CODE/results\"; echo ok > \"$JOB_CODE/results/r1.txt\""]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let s = fx.wait_state(&id, "done");
    let note = s["note"].as_str().unwrap();
    assert!(note.contains("NOT fetched") && note.contains(&format!("job reattach {id}")), "{s}");
    assert_eq!((s["exit"].as_i64(), s.get("fetched")), (Some(0), None), "{s}");
}

/// The machine's `exit` file is empty (a full disk, a power cut) and the run's process is gone.
#[cfg(target_os = "linux")]
#[test]
fn an_empty_exit_file_is_an_outcome_lost_on_the_node_and_frees_the_machine() {
    let mut fx = Fx::droppable("noexit", "1h");
    let id = fx.held_run(&[], "true");
    let (_, queued) = fx.run(&["--on", "node1", "--project", "proj"], &["true"]);
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    let dir = fx.remote.join("w/proj/.job").join(&id);
    let runner = std::fs::read_to_string(dir.join("pid")).unwrap().trim().to_string();
    Command::new("kill").args(["-KILL", "--", &format!("-{runner}")]).output().unwrap();
    std::fs::write(dir.join("exit"), "").unwrap();
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("outcome lost on the node"), "{s}");
    fx.wait_state(&queued, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn a_follower_that_hangs_after_reaching_the_machine_is_ended() {
    let mut fx = Fx::droppable("hangreached", "3s");
    fx.env.push(("JOBRS_TEST_LINK_REACH", "1".into()));
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("hang_reached");
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("link lost for 3s"), "{s}");
}

#[cfg(target_os = "linux")]
#[test]
fn drops_that_never_see_the_run_do_not_restart_link_lost_for() {
    let mut fx = Fx::droppable("dropreached", "3s");
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("drop_reached");
    fx.link_up();
    let s = fx.wait_state(&id, "failed");
    assert!(s["note"].as_str().unwrap().contains("link lost for 3s"), "{s}");
}

#[cfg(target_os = "linux")]
#[test]
fn job_reattach_starts_nothing_where_the_machine_has_no_run() {
    let mut fx = Fx::droppable("reattachnone", "1h");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj", "--wait"], &["echo x >> \"$HOME/starts\""]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    std::fs::remove_dir_all(fx.remote.join("w/proj/.job").join(&id)).unwrap();
    let o = fx.job(&["reattach", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let new = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(new.clone());
    let s = fx.wait_state(&new, "failed");
    assert!(s["note"].as_str().is_some_and(|n| n.contains("no run of")), "{s}");
    assert_eq!(std::fs::read_to_string(fx.remote.join("starts")).unwrap().lines().count(), 1);
}

/// The link dies before the machine's first line gets back: the run has started all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_link_that_drops_before_the_start_is_confirmed_is_asked_and_not_recorded_failed() {
    let mut fx = Fx::droppable("dropstart", "1h");
    fx.touch("drop_start");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &["until [ -e \"$HOME/go\" ]; do sleep 0.05; done"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let mut s = fx.wait_state(&id, "running");
    // `running` is also the state before the drop is seen
    for _ in 0..80 {
        if events(&s) == ["dropped", "reattached"] {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        s = fx.show(&id);
    }
    assert_eq!(events(&s), ["dropped", "reattached"], "{s}");
    fx.touch("go");
    fx.wait_state(&id, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn a_follower_slow_to_drain_after_ssh_ends_is_read_to_its_exit_line() {
    let mut fx = Fx::droppable("slowtail", "1h");
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("slow_tail");
    fx.link_up();
    fx.wait_state(&id, "done");
    assert!(fx.logs(&id).contains("slow 16"));
    fx.touch("go");
}

#[cfg(target_os = "linux")]
#[test]
fn each_line_of_the_runs_log_is_written_once_however_often_the_link_drops() {
    let mut fx = Fx::droppable("once", "1h");
    let id = fx.held_run(&[], "echo second; until [ -e \"$HOME/go2\" ]; do sleep 0.05; done; echo third");
    for round in 0..2 {
        fx.touch("no_link");
        fx.wait_state(&id, "link-lost");
        if round == 0 {
            fx.touch("go");
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        fx.link_up();
        fx.wait_state(&id, "running");
    }
    fx.touch("go2");
    fx.wait_state(&id, "done");
    let log = fx.logs(&id);
    for want in ["up", "second", "third"] {
        assert_eq!(log.lines().filter(|l| *l == want).count(), 1, "{want}: {log}");
    }
}

/// The start got no answer and none comes: a mistyped node or a VPN that stays down must not hold the queue for `link_lost_for`.
#[cfg(target_os = "linux")]
#[test]
fn a_start_that_is_never_answered_fails_after_the_short_bound_with_sshs_own_words() {
    let mut fx = Fx::droppable("startmute", "1h");
    fx.env.push(("JOBRS_TEST_LINK_START", "2".into()));
    fx.touch("start_unanswered");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let s = fx.wait_state(&id, "failed");
    let note = s["note"].as_str().unwrap();
    assert!(note.contains("Broken pipe") && note.contains("not known"), "{s}");
    assert_eq!((s["exit"].as_i64(), events(&s)), (Some(255), vec!["dropped", "gave-up"]), "{s}");
    let o = fx.job(&["again", &id]);
    let said = text(&o.stdout);
    assert!(o.status.success() && said.contains(&format!("grep -lzsxF JOB_RUN_ID={id} /proc/[0-9]*/environ")), "{said}{}", text(&o.stderr));
    fx.ids.push(said.split_whitespace().next().unwrap().to_string());
}

/// ssh that never connected started nothing: the job fails at once.
#[cfg(target_os = "linux")]
#[test]
fn a_start_whose_connection_was_never_made_fails_at_once() {
    let mut fx = Fx::droppable("startrefused", "1h");
    fx.touch("refuse_run");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &["true"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let s = fx.wait_state(&id, "failed");
    assert_eq!((s["exit"].as_i64(), s.get("link")), (Some(255), None), "{s}");
    assert!(fx.logs(&id).contains("No route to host"));
}

/// Once the run is seen going, `link_lost_for` counts, not the short bound of an unanswered start.
#[cfg(target_os = "linux")]
#[test]
fn a_run_seen_going_after_an_unanswered_start_is_waited_for_past_the_short_bound() {
    let mut fx = Fx::droppable("startseen", "1h");
    fx.env.push(("JOBRS_TEST_LINK_START", "3".into()));
    fx.touch("drop_start");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &["until [ -e \"$HOME/go\" ]; do sleep 0.05; done"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    // the follower has seen the run going (`running` alone is also the state before the drop is seen)
    for _ in 0..80 {
        if events(&fx.show(&id)).contains(&"reattached") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(events(&fx.show(&id)), ["dropped", "reattached"]);
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(fx.show(&id)["state"], "link-lost");
    fx.link_up();
    fx.touch("go");
    fx.wait_state(&id, "done");
}

/// A job registered before the script said where it is: its follower has only the exit code, which is believed.
#[cfg(target_os = "linux")]
#[test]
fn a_reattach_of_a_job_from_before_the_marker_lines_is_trusted_by_its_exit_code() {
    let mut fx = Fx::droppable("oldform", "2s");
    fx.env.push(("JOBRS_TEST_LINK_START", "2".into()));
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "failed");
    fx.link_up();
    // On a real machine the run goes on. Here the job's end killed it with the job's other processes, so the test, which is
    // outside the job, stands one up in its place.
    let dir = fx.remote.join("w/proj/.job").join(&id);
    let go = fx.remote.join("go_old");
    let log = std::fs::File::create(dir.join("log")).unwrap();
    let script = "echo up; until [ -e \"$1\" ]; do sleep 0.05; done; echo 0 > \"$2\"";
    let mut run = Command::new("bash").args(["-c", script, "run"]).arg(&go).arg(dir.join("exit")).env("JOB_RUN_ID", &id).stdout(log).spawn().unwrap();
    std::fs::write(dir.join("pid"), format!("{}\n", run.id())).unwrap();
    // the stored command as it was before (the script of that time from its `else` on)
    let file = fx.state.join("jobs").join(format!("{id}.json"));
    let mut rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let cmd = rec["cmd"].as_str().unwrap();
    let head = &cmd[..cmd.find(r#"P="$(cat "$D/pid")"; else"#).unwrap()];
    let guard = &head[head.find(r#"[ -z "${JOB_FOLLOW_ONLY-}" ]"#).unwrap()..head.find(r#"mkdir -p "$D"; JOB_RUN_ID"#).unwrap()];
    let head = head.replace(guard, "").replace(r####"echo "### job-link $J reached" >&2; "####, "");
    let old = head + r####"else echo "### following the run already started in $D"; fi; tail -n +1 -F --pid="$(cat "$D/pid")" "$D/log" 2>/dev/null || true; if [ -f "$D/exit" ]; then exit "$(cat "$D/exit")"; fi; echo "### the run on this machine ended without writing its exit code ($D/exit): it was killed, or the machine restarted" >&2; exit 125'"####;
    assert!(!old.contains("job-link"), "{old}");
    rec["cmd"] = old.into();
    std::fs::write(&file, serde_json::to_vec(&rec).unwrap()).unwrap();
    fx.env.retain(|(k, _)| *k != "JOB_LINK_LOST_FOR");
    fx.env.push(("JOB_LINK_LOST_FOR", "1h".into()));
    let o = fx.job(&["reattach", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let new = text(&o.stdout).split_whitespace().next().unwrap().to_string();
    fx.ids.push(new.clone());
    fx.wait_log(&new, "\nup\n");
    fx.touch("no_link");
    fx.wait_state(&new, "link-lost");
    fx.link_up();
    // longer than the short bound of an unanswered start
    std::thread::sleep(std::time::Duration::from_secs(4));
    std::fs::write(&go, "").unwrap();
    run.wait().unwrap();
    let s = fx.wait_state(&new, "done");
    assert_eq!(s["exit"], 0, "{s}");
}

/// A sign-in that takes longer than the short bound must not record a run that may be going as failed.
#[cfg(target_os = "linux")]
#[test]
fn an_unanswered_start_is_not_timed_out_while_the_vpn_is_down() {
    let mut fx = Fx::droppable("startvpn", "1h");
    fx.env.push(("JOBRS_TEST_LINK_START", "2".into()));
    fx.touch("drop_start");
    let (o, id) = fx.run(&["--on", "node1", "--project", "proj"], &["until [ -e \"$HOME/go\" ]; do sleep 0.05; done"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let vpn = fx.state.join("vpn.json");
    let down = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        std::fs::write(&vpn, serde_json::json!({"session": {"up": false, "since": now, "exact": false, "seen": now}, "history": []}).to_string()).unwrap();
    };
    down();
    // the run has started there; only then is the link down for the calls that ask after it
    fx.wait_file(&fx.remote.join("w/proj/.job").join(&id).join("pid"));
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    std::thread::sleep(std::time::Duration::from_secs(5));
    down();
    assert_eq!(fx.show(&id)["state"], "link-lost", "{}", fx.show(&id));
    fx.link_up();
    std::fs::remove_file(&vpn).unwrap();
    fx.touch("go");
    fx.wait_state(&id, "done");
}

/// An attempt that starts inside `link_lost_for` has its whole own limit, not what is left of the window.
#[cfg(target_os = "linux")]
#[test]
fn the_last_attempt_inside_the_window_is_not_cut_short() {
    let mut fx = Fx::droppable("lastfull", "3s");
    let id = fx.held_run(&[], "true");
    fx.touch("no_link");
    fx.wait_state(&id, "link-lost");
    fx.touch("slow_reach");
    fx.link_up();
    fx.wait_state(&id, "running");
    fx.touch("go");
    fx.wait_state(&id, "done");
}

// ------------------------------------------------------- externals: a second pinned repo beside the commit (job_externals.toml)

/// What the fixture's externals tests share: a second repo `extrepo` beside the project, and the project's pin of it.
impl Fx {
    /// Write `files` into the repo beside the project called `name` (made on the first call) and commit them; the commit's id.
    fn external(&self, name: &str, files: &[(&str, &str)]) -> String {
        let repo = self.repo.parent().unwrap().join(name);
        if !repo.join(".git").exists() {
            std::fs::create_dir_all(&repo).unwrap();
            sh(&repo, "git", &["init", "-q", "-b", "main"]);
            for (k, v) in [("user.email", "t@t"), ("user.name", "t")] {
                sh(&repo, "git", &["config", k, v]);
            }
        }
        for (f, body) in files {
            std::fs::write(repo.join(f), body).unwrap();
        }
        sh(&repo, "git", &["add", "-A"]);
        sh(&repo, "git", &["commit", "-qm", "external"]);
        sh(&repo, "git", &["rev-parse", "HEAD"])
    }

    /// Commit and push `files` in the project; the commit's id.
    fn push(&self, files: &[(&str, &str)]) -> String {
        for (f, body) in files {
            let at = self.repo.join(f);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, body).unwrap();
        }
        sh(&self.repo, "git", &["add", "-A"]);
        sh(&self.repo, "git", &["commit", "-qm", "pin"]);
        sh(&self.repo, "git", &["push", "-q", "origin", "main"]);
        sh(&self.repo, "git", &["rev-parse", "HEAD"])
    }

    /// The machine's folders of external `name`, in name order.
    fn ext_dirs(&self, name: &str) -> Vec<PathBuf> {
        let at = self.remote.join("w/ext").join(name);
        if !at.exists() {
            return Vec::new();
        }
        let mut out: Vec<PathBuf> = std::fs::read_dir(at).unwrap().map(|e| e.unwrap().path()).collect();
        out.sort();
        out
    }

    fn read_remote(&self, f: &str) -> String {
        std::fs::read_to_string(self.remote.join(f)).unwrap_or_default()
    }

    /// Run `true` on node1 to its end; the job's id. Panics when the job did not succeed.
    fn ok_on(&mut self, extra: &[&str], cmd: &str) -> String {
        let mut a = vec!["--on", "node1", "--wait", "--retry"];
        a.extend_from_slice(extra);
        let (o, id) = self.run(&a, &[cmd]);
        assert!(o.status.success(), "{}{}{}", text(&o.stdout), text(&o.stderr), text(&self.job(&["logs", &id]).stdout));
        id
    }
}

fn pin(commit: &str, build: &str) -> String {
    format!("[extrepo]\ncommit = \"{commit}\"\nbuild = '{build}'\n")
}

const BUILD: &str = r#"echo built >> "$HOME/builds"; echo "threads=$JOB_THREADS" > built.txt"#;

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_pinned_external_repo_is_built_on_the_machine_and_the_run_sees_it() {
    let mut fx = Fx::new("extrun");
    let want = fx.external("extrepo", &[("app.txt", "version one\n")]);
    // a later commit of the external is not what is pinned
    fx.external("extrepo", &[("app.txt", "version two\n")]);
    fx.push(&[("job_externals.toml", &pin(&want, BUILD))]);
    let id = fx.ok_on(&["--threads", "3"], "echo ext=$JOB_EXT_EXTREPO; cat \"$JOB_EXT_EXTREPO\"/app.txt \"$JOB_EXT_EXTREPO\"/.job_commit \"$JOB_EXT_EXTREPO\"/built.txt");
    let dirs = fx.ext_dirs("extrepo");
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains(&format!("ext={}\nversion one\n{want}\nthreads=3\n", dirs[0].display())), "{log}");
    assert!(!dirs[0].join(".git").exists(), ".git stays on the PC");
    let write = std::fs::metadata(dirs[0].join("app.txt")).unwrap().permissions().mode() & 0o222;
    assert_eq!(write, 0, "a ready external is read-only");
    let show = fx.show(&id);
    let key = dirs[0].file_name().unwrap().to_str().unwrap().strip_prefix("x_").unwrap().to_string();
    assert_eq!(show["externals"], serde_json::json!([{"name": "extrepo", "commit": want, "key": key}]), "{show}");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn two_jobs_with_the_same_pin_build_once_wherever_the_repo_is_named_from() {
    let mut fx = Fx::new("extonce");
    let want = fx.external("elsewhere", &[("app.txt", "one\n")]);
    fx.push(&[("job_externals.toml", &pin(&want, BUILD))]);
    let at = fx.repo.parent().unwrap().join("elsewhere");
    fx.ok_on(&["--external", &format!("extrepo={}", at.display())], "true");
    fx.env.push(("JOB_EXTERNAL_EXTREPO", at.display().to_string()));
    let id = fx.ok_on(&[], "cat \"$JOB_EXT_EXTREPO\"/app.txt");
    assert!(text(&fx.job(&["logs", &id]).stdout).contains("\none\n"));
    assert_eq!(fx.read_remote("builds"), "built\n");
    assert_eq!(fx.ext_dirs("extrepo").len(), 1);
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_new_commit_build_text_or_main_environment_gives_a_new_external_folder() {
    let mut fx = Fx::new("extkey");
    let one = fx.external("extrepo", &[("app.txt", "one\n")]);
    fx.push(&[("job_externals.toml", &pin(&one, BUILD))]);
    fx.ok_on(&[], "true");
    let first = fx.ext_dirs("extrepo").remove(0);
    let two = fx.external("extrepo", &[("app.txt", "two\n")]);
    let other_build = format!("{BUILD}; true");
    let changes: [(&str, String); 3] = [
        ("job_externals.toml", pin(&two, BUILD)),
        ("job_externals.toml", pin(&two, &other_build)),
        ("pixi.lock", "lock two\n".to_string()),
    ];
    for (i, (file, body)) in changes.iter().enumerate() {
        fx.push(&[(file, body)]);
        fx.ok_on(&[], "true");
        assert_eq!(fx.ext_dirs("extrepo").len(), i + 2, "change {i}: {:?}", fx.ext_dirs("extrepo"));
    }
    assert_eq!(fx.read_remote("builds"), "built\n".repeat(4));
    assert_eq!(std::fs::read_to_string(first.join("app.txt")).unwrap(), "one\n", "the old folder is untouched");
    assert_eq!(std::fs::read_to_string(first.join(".job_commit")).unwrap(), format!("{one}\n"));
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn a_failed_external_build_refuses_the_job_and_the_next_job_builds_again() {
    let mut fx = Fx::new("extfail");
    let want = fx.external("extrepo", &[("app.txt", "one\n")]);
    let build = r#"echo tried >> "$HOME/builds"; echo "compiler says boom"; [ -e "$HOME/build_ok" ] || exit 7"#;
    fx.push(&[("job_externals.toml", &pin(&want, build))]);
    let (o, id) = fx.run(&["--on", "node1", "--wait"], &[": > \"$HOME/ran\""]);
    assert!(!o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let s = fx.show(&id);
    assert_eq!(s["exit"].as_i64(), Some(78), "setup broken: {s}");
    let log = text(&fx.job(&["logs", &id]).stdout);
    assert!(log.contains("compiler says boom\n") && log.contains("external extrepo: refused: its build failed") && log.contains("(exit 7)"), "{log}");
    assert!(!fx.remote.join("ran").exists(), "the command did not run");
    let dir = fx.ext_dirs("extrepo").remove(0);
    assert!(!dir.join(".ready").exists() && !dir.join(".installing").exists(), "no ready mark and no lock left");
    std::fs::write(fx.remote.join("build_ok"), "").unwrap();
    fx.ok_on(&[], "true");
    assert_eq!(fx.read_remote("builds"), "tried\ntried\n");
    assert!(dir.join(".ready").exists());
}

#[test]
fn a_bad_external_pin_is_refused_with_its_cause() {
    let mut fx = Fx::new("extbad");
    let want = fx.external("extrepo", &[("app.txt", "one\n")]);
    let absent = "0123456789012345678901234567890123456789";
    let cases: [(String, &[&str], &str); 8] = [
        (pin(&want[..12], "true"), &[], "full 40-character commit id"),
        (pin("main", "true"), &[], "full 40-character commit id"),
        (pin(absent, "true"), &[], "holds commit"),
        (format!("[gone]\ncommit = \"{want}\"\nbuild = \"true\"\n"), &[], "JOB_EXTERNAL_GONE"),
        (format!("{}branch = \"main\"\n", pin(&want, "true")), &[], "unknown key \"branch\""),
        ("[extrepo".to_string(), &[], "not valid TOML"),
        (format!("[Ext-Repo]\ncommit = \"{want}\"\nbuild = \"true\"\n"), &[], "[a-z0-9_]"),
        (pin(&want, "true"), &["--external", "typo=/nowhere"], "\"typo\""),
    ];
    for (body, extra, cause) in cases {
        fx.push(&[("job_externals.toml", &body)]);
        let mut a = vec!["--on", "node1", "--retry"];
        a.extend_from_slice(extra);
        let (o, _) = fx.run(&a, &["true"]);
        assert!(!o.status.success() && text(&o.stderr).contains(cause), "{body:?} {extra:?}: {}{}", text(&o.stdout), text(&o.stderr));
    }
    // the missing repo's refusal names the three places tried
    fx.push(&[("job_externals.toml", &format!("[gone]\ncommit = \"{want}\"\nbuild = \"true\"\n"))]);
    let (o, _) = fx.run(&["--on", "node1", "--retry"], &["true"]);
    let e = text(&o.stderr);
    assert!(e.contains("--external gone=PATH") && e.contains("JOB_EXTERNAL_GONE") && e.contains(&fx.repo.parent().unwrap().join("gone").display().to_string()), "{e}");
    assert!(!fx.state.join("jobs").exists() || std::fs::read_dir(fx.state.join("jobs")).unwrap().count() == 0, "a refused run leaves no record");
    assert!(!fx.remote.join("w/ext").exists(), "nothing reached the machine");
}

// Linux only: the stand-in ssh runs the Linux probe script of a cluster machine (`nproc`, GNU tools)
#[cfg(target_os = "linux")]
#[test]
fn an_externals_pixi_manifest_is_taken_out_and_the_commits_own_rule_stays() {
    let mut fx = Fx::new("extmanifest");
    let want = fx.external("extrepo", &[("app.txt", "one\n"), ("pixi.toml", "[workspace]\nname = \"ext\"\n"), ("pixi.lock", "lock ext\n")]);
    fx.push(&[("job_externals.toml", &pin(&want, "true"))]);
    fx.ok_on(&[], "true");
    let dir = fx.ext_dirs("extrepo").remove(0);
    assert!(dir.join("app.txt").exists() && !dir.join("pixi.toml").exists() && !dir.join("pixi.lock").exists(), "{}", dir.display());
    fx.push(&[("sub/pixi.toml", "[workspace]\nname = \"two\"\n")]);
    let (o, _) = fx.run(&["--on", "node1", "--retry"], &["true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("holds a second pixi manifest, sub/pixi.toml"), "{}", text(&o.stderr));
}
