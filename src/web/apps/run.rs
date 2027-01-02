//! The background commands of add-ons (`command` + `run` in `app.toml`; an argument list, never a shell line): started and stopped as units of the user's systemd
//! (`systemd-run --user`, no slice of the jobs' own: an add-on is not a job and does not count against the jobs' memory cap), or, on
//! a machine without systemd (`JOB_BACKEND=posix`), as child processes. `while-open` commands run while a view mark of the app is
//! under 30 s old; `always` commands run while the server does. A command that stops by itself is started again, but not oftener
//! than every 30 s. A start that fails, and a command that exits by itself, keep their cause (the exit and the last line it printed), which
//! the Apps list shows. A command is stopped and started again when its `command`, folder or `api` setting changes in `app.toml`.
//!
//! Each command gets its own port (`$PORT`, chosen here, only for apps with `api = true`) and a secret (`$JOB_APP_SECRET`) that the proxy
//! sends with every call; the command refuses a call without it. A server stops only the units it started itself: the unit prefix holds an
//! id of this server's state folder, so another server (a test, a second copy) never stops them.

use crate::core::loginenv;
use crate::run::choose::{self, Kind};
use crate::core::userbus;
use crate::run::proc;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A view mark counts as "open" for this long.
pub const OPEN_S: f64 = 30.0;
/// A command is started again no sooner than this after the last attempt.
pub const RESTART_S: f64 = 30.0;

/// What one command needs to start.
pub struct Unit<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
    pub command: &'a [String],
    pub port: Option<u16>,
    /// `$JOB_APP_SECRET`: the proxy sends it with each call, and the command refuses a call without it.
    pub secret: &'a str,
    /// `$JOB_APP_STATE`: the app's own folder inside the core's state folder, where it keeps what it writes (never its app folder).
    pub data: &'a Path,
    /// What every add-on command is told about the core: `JOB_BIN` (this program) and `JOB_CORE_URL`.
    pub env: &'a [(String, String)],
}

pub trait Runner: Send + Sync {
    fn start(&self, u: &Unit) -> Result<(), String>;
    fn stop(&self, name: &str) -> Result<(), String>;
    /// The names of the commands running now.
    fn running(&self) -> Result<HashSet<String>, String>;
    /// What a command that ended by itself left behind: its exit and the last line it printed.
    fn last_words(&self, name: &str) -> String;
}

/// A unit per command: `systemd-run --user`.
pub struct SystemdRunner {
    pub prefix: String,
}

impl SystemdRunner {
    fn unit(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// The `systemd-run` arguments of one command.
    pub fn start_args(&self, u: &Unit) -> Result<Vec<String>, String> {
        let mut a: Vec<String> = ["--user", "--collect", "--quiet"].iter().map(|s| s.to_string()).collect();
        a.push(format!("--unit={}", self.unit(u.name)));
        a.push(format!("--working-directory={}", u.dir.display()));
        a.push(format!("--setenv=JOB_APP_NAME={}", u.name));
        a.push(format!("--setenv=JOB_APP_DIR={}", u.dir.display()));
        a.push(format!("--setenv=JOB_APP_SECRET={}", u.secret));
        a.push(format!("--setenv=JOB_APP_STATE={}", u.data.display()));
        if let Some(p) = u.port {
            a.push(format!("--setenv=PORT={p}"));
        }
        for (k, v) in u.env {
            a.push(format!("--setenv={k}={v}"));
        }
        a.push("--".into());
        a.extend(supervised(u)?);
        Ok(a)
    }
}

/// The command line that starts a command under `job _supervise`, which ends the command and everything it started when the command exits, when it
/// is stopped, and when this server is gone (`--watch`: the server's pid, checked twice a second). The same line serves both back-ends.
fn supervised(u: &Unit) -> Result<Vec<String>, String> {
    let exe = crate::core::exe::to_run().map_err(|e| e.to_string())?.display().to_string();
    let mut v = vec![exe, "_supervise".to_string(), "--watch".to_string(), std::process::id().to_string(), "--".to_string()];
    v.extend(super::manifest::argv(u.dir, u.command, false));
    Ok(v)
}

impl Runner for SystemdRunner {
    fn start(&self, u: &Unit) -> Result<(), String> {
        let o = proc::run(userbus::command("systemd-run").args(self.start_args(u)?), Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        if o.succeeded() {
            Ok(())
        } else {
            Err(format!("systemd-run failed: {}", o.stderr.trim()))
        }
    }

    fn stop(&self, name: &str) -> Result<(), String> {
        let o = proc::run(userbus::command("systemctl").args(["--user", "stop", &format!("{}.service", self.unit(name))]), Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        if o.succeeded() {
            Ok(())
        } else {
            Err(format!("systemctl stop failed: {}", o.stderr.trim()))
        }
    }

    fn running(&self) -> Result<HashSet<String>, String> {
        let pat = format!("{}*.service", self.prefix);
        let o = proc::run(userbus::command("systemctl").args(["--user", "list-units", "--plain", "--no-legend", "--no-pager", "--state=active,activating,deactivating,reloading", "--type=service", &pat]), Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        if !o.succeeded() {
            return Err(format!("systemctl list-units failed: {}", o.stderr.trim()));
        }
        Ok(o.stdout.lines().filter_map(|l| l.split_whitespace().next()).filter_map(|u| u.strip_prefix(self.prefix.as_str())).filter_map(|u| u.strip_suffix(".service")).map(str::to_string).collect())
    }

    fn last_words(&self, name: &str) -> String {
        // the unit is gone (`--collect`); its journal is not
        let r = proc::run(std::process::Command::new("journalctl").args(["--user", "-u", &format!("{}.service", self.unit(name)), "-n", "1", "--no-pager", "-o", "cat"]), Some(Duration::from_secs(10)));
        match r {
            Ok(o) if o.succeeded() && !o.stdout.trim().is_empty() => format!("exited by itself; its last line: {}", o.stdout.trim()),
            Ok(o) => format!("exited by itself; the journal of {} holds no line ({})", self.unit(name), o.stderr.trim()),
            Err(e) => format!("exited by itself; its journal could not be read: {e}"),
        }
    }
}

/// A child process per command, for a machine without systemd. Each runs under `job _supervise`, which ends the command and what it started
/// when the server ends (it watches the server, and has a parent-death signal too). A server that restarts finds none of its old commands.
/// The guard holds against careless apps, not hostile ones (plan/specs/apps_core.md).
pub struct PosixRunner {
    pub log_dir: PathBuf,
    kids: Mutex<HashMap<String, std::process::Child>>,
    /// How each command that ended by itself ended.
    ended: Mutex<HashMap<String, String>>,
}

impl PosixRunner {
    pub fn new(log_dir: PathBuf) -> PosixRunner {
        PosixRunner { log_dir, kids: Mutex::new(HashMap::new()), ended: Mutex::new(HashMap::new()) }
    }
}

/// The command gets descriptors 0, 1 and 2 only. The command outlives requests, so a client's connection it inherited would stay
/// open after the answer, and the client would never read its end. macOS has no `accept4`, so a connection has no close-on-exec
/// flag for a moment after `accept`: the flag is set here, in the forked child, on all that it holds.
fn only_standard_descriptors(c: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: getdtablesize only reads a limit of this process
    let limit = unsafe { libc::getdtablesize() };
    // SAFETY: the closure only calls fcntl, which is async-signal-safe
    unsafe {
        c.pre_exec(move || {
            for fd in 3..limit {
                // close-on-exec rather than close: the standard library reports a failed exec through a descriptor of its own
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
                    let e = std::io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EBADF) {
                        return Err(e);
                    }
                }
            }
            Ok(())
        });
    }
}

impl Runner for PosixRunner {
    fn start(&self, u: &Unit) -> Result<(), String> {
        use std::os::unix::process::CommandExt;
        std::fs::create_dir_all(&self.log_dir).map_err(|e| format!("cannot make {}: {e}", self.log_dir.display()))?;
        let log = self.log_dir.join(format!("{}.log", u.name));
        let out = std::fs::OpenOptions::new().create(true).append(true).open(&log).map_err(|e| format!("cannot open {}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| format!("cannot open {}: {e}", log.display()))?;
        // the command runs under `job _supervise`, in a process group of its own: stop and a dead server end the whole group (see supervise.rs)
        let av = supervised(u)?;
        let mut c = std::process::Command::new(crate::core::testrun::program(&av[0])?);
        c.args(&av[1..]);
        c.current_dir(u.dir).env("JOB_APP_NAME", u.name).env("JOB_APP_DIR", u.dir).env("JOB_APP_SECRET", u.secret).env("JOB_APP_STATE", u.data).stdin(std::process::Stdio::null()).stdout(out).stderr(err).process_group(0);
        // Linux only: macOS has no parent-death signal; there the supervisor's `--watch` ends the command when the server is gone
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the closure only calls prctl and getppid, which are async-signal-safe.
            let server_pid = i32::try_from(std::process::id()).expect("a pid fits an i32");
            unsafe {
                c.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // the server may have died between the fork and the prctl: then the signal will never come
                    if libc::getppid() != server_pid {
                        return Err(std::io::Error::other("the server ended while its command was starting"));
                    }
                    Ok(())
                });
            }
        }
        if let Some(p) = u.port {
            c.env("PORT", p.to_string());
        }
        c.envs(u.env.iter().map(|(k, v)| (k, v)));
        only_standard_descriptors(&mut c);
        let kid = c.spawn().map_err(|e| format!("cannot start `{}`: {e}", u.command.join(" ")))?;
        self.kids.lock().expect("kids lock").insert(u.name.to_string(), kid);
        Ok(())
    }

    fn stop(&self, name: &str) -> Result<(), String> {
        let Some(mut kid) = self.kids.lock().expect("kids lock").remove(name) else { return Err(format!("{name}: no child of this server to stop")) };
        let pgid = i32::try_from(kid.id()).expect("a pid fits an i32");
        // SAFETY: killpg only sends a signal to the process group this server made for the command.
        unsafe { libc::killpg(pgid, libc::SIGTERM) };
        for _ in 0..150 {
            if kid.try_wait().map_err(|e| format!("cannot wait for {name}: {e}"))?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // SAFETY: as above.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        kid.wait().map_err(|e| format!("cannot wait for {name}: {e}"))?;
        Ok(())
    }

    fn running(&self) -> Result<HashSet<String>, String> {
        let mut kids = self.kids.lock().expect("kids lock");
        let mut gone = vec![];
        let mut alive = HashSet::new();
        for (n, k) in kids.iter_mut() {
            match k.try_wait().map_err(|e| format!("cannot wait for {n}: {e}"))? {
                Some(st) => {
                    self.ended.lock().expect("ended lock").insert(n.clone(), st.to_string());
                    gone.push(n.clone());
                }
                None => {
                    alive.insert(n.clone());
                }
            }
        }
        for n in gone {
            kids.remove(&n);
        }
        Ok(alive)
    }

    fn last_words(&self, name: &str) -> String {
        // fallback: a command whose exit was not seen (it ended before this server looked) reports an unknown exit, not a guess
        let how = self.ended.lock().expect("ended lock").get(name).cloned().unwrap_or_else(|| "an unknown exit".to_string());
        let log = self.log_dir.join(format!("{name}.log"));
        match std::fs::read_to_string(&log) {
            Ok(t) => match t.lines().rev().find(|l| !l.trim().is_empty()) {
                Some(l) => format!("exited by itself ({how}); its last line: {l}"),
                None => format!("exited by itself ({how}); it printed nothing to {}", log.display()),
            },
            Err(e) => format!("exited by itself ({how}); cannot read {}: {e}", log.display()),
        }
    }
}

/// One command that should exist, and whether it should run now.
pub struct Want {
    pub name: String,
    pub dir: PathBuf,
    pub command: Vec<String>,
    /// `api = true`: the command gets a port of the core's choosing.
    pub api: bool,
    pub run: bool,
}

#[derive(Default)]
struct Slot {
    last_attempt: f64,
    error: Option<String>,
    /// Started by this server and not yet seen ended.
    started: bool,
    /// What it was started with: the command, the folder and whether it has an API. A change restarts it.
    spec: (Vec<String>, PathBuf, bool),
    /// Where the proxy reaches it (`api = true` only) and the secret it was given.
    endpoint: Option<(u16, String)>,
}

/// Reads one variable of this process.
pub type ServiceEnv = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct Manager {
    /// This process's variables (replaced in tests): an add-on command gets the user's login `PATH` from them.
    pub service_env: ServiceEnv,
    runner: Mutex<Option<Arc<dyn Runner>>>,
    slots: Mutex<HashMap<String, Slot>>,
    /// The cause that no runner could be chosen, kept for the list.
    runner_error: Mutex<Option<String>>,
    wake: (Mutex<bool>, Condvar),
    log_dir: PathBuf,
    /// Told to every command (see `Unit::env`).
    env: Mutex<Vec<(String, String)>>,
}

/// The unit-name prefix of the server whose command logs live in `log_dir` (inside its state folder): `jobapp-<id>-`, with `<id>` the
/// first 8 hex digits of a hash of that folder, so no other server (a test, a second copy, another user's state) shares it or stops its
/// units. A test run (`JOBRS_TEST_UNITS`) must not touch the live PC's units: `jobrs-test-app-<id>-`.
pub fn unit_prefix(log_dir: &Path) -> String {
    let h = ring::digest::digest(&ring::digest::SHA256, log_dir.to_string_lossy().as_bytes());
    let id: String = h.as_ref()[..4].iter().map(|b| format!("{b:02x}")).collect();
    let base = if std::env::var(crate::cli::ctx::TEST_ENV).is_ok_and(|v| !v.is_empty()) { "jobrs-test-app-" } else { "jobapp-" };
    format!("{base}{id}-")
}

/// A port nothing listens on now: the core picks it, the command listens on it (`$PORT`).
fn free_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("cannot find a free port: {e}"))?;
    l.local_addr().map(|a| a.port()).map_err(|e| format!("cannot find a free port: {e}"))
}

fn new_secret() -> Result<String, String> {
    let mut b = [0u8; 16];
    crate::core::random::fill(&mut b).map_err(|e| format!("the system gives no random bytes: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Manager {
    pub fn new(log_dir: PathBuf, env: Vec<(String, String)>) -> Manager {
        Manager { service_env: Box::new(|k| std::env::var(k).ok()), // fallback: a variable that is not set or not text is absent
            runner: Mutex::new(None), slots: Mutex::new(HashMap::new()), runner_error: Mutex::new(None), wake: (Mutex::new(false), Condvar::new()), log_dir, env: Mutex::new(env) }
    }

    /// What every command is told about the core (set once the server knows the address it listens on).
    pub fn set_env(&self, env: Vec<(String, String)>) {
        *self.env.lock().expect("env lock") = env;
    }

    /// `env` with the user's login `PATH`: a command inherits this service's bare one (or the user manager's).
    fn with_login_path(&self, env: &[(String, String)]) -> Vec<(String, String)> {
        let mut env = env.to_vec();
        if let Some(own) = (self.service_env)("PATH").filter(|_| env.iter().all(|(k, _)| k != "PATH")) {
            env.push(("PATH".into(), loginenv::path(&own, &*self.service_env, loginenv::LIMIT)));
        }
        env
    }

    /// Replace the runner (tests).
    pub fn set_runner(&self, r: Arc<dyn Runner>) {
        *self.runner.lock().expect("runner lock") = Some(r);
    }

    fn runner(&self) -> Result<Arc<dyn Runner>, String> {
        let mut g = self.runner.lock().expect("runner lock");
        if let Some(r) = g.as_ref() {
            return Ok(Arc::clone(r));
        }
        let c = choose::choose(false).map_err(|e| format!("no way to start add-on commands: {e}"))?;
        let r: Arc<dyn Runner> = match c.kind {
            Kind::Posix => Arc::new(PosixRunner::new(self.log_dir.clone())),
            Kind::Systemd => Arc::new(SystemdRunner { prefix: unit_prefix(&self.log_dir) }),
        };
        *g = Some(Arc::clone(&r));
        Ok(r)
    }

    pub fn wake(&self) {
        *self.wake.0.lock().expect("wake lock") = true;
        self.wake.1.notify_all();
    }

    /// Sleep until `secs` pass or `wake` is called.
    pub fn wait(&self, secs: f64) {
        let g = self.wake.0.lock().expect("wake lock");
        let (mut g, _) = self.wake.1.wait_timeout_while(g, Duration::from_secs_f64(secs), |w| !*w).expect("wake lock");
        *g = false;
    }

    /// The cause the last start of this app's command failed, or that no runner exists.
    pub fn error(&self, name: &str) -> Option<String> {
        self.slots.lock().expect("slots lock").get(name).and_then(|s| s.error.clone()).or_else(|| self.runner_error.lock().expect("runner error lock").clone())
    }

    /// Is the command running now (as the runner last said)?
    pub fn is_running(&self, name: &str) -> bool {
        self.runner().is_ok_and(|r| r.running().is_ok_and(|s| s.contains(name)))
    }

    /// Where the proxy reaches the command of app `name` and the secret it was started with; none while it has not been started
    /// (an `api` app only).
    pub fn endpoint(&self, name: &str) -> Option<(u16, String)> {
        self.slots.lock().expect("slots lock").get(name).and_then(|s| s.endpoint.clone())
    }

    /// One pass: start what should run and does not, stop what runs and should not (and every command of this server's prefix that no
    /// app declares any more), restart a command whose definition changed. Failures are kept per app and printed once per change.
    pub fn tick(&self, wants: &[Want], now: f64) {
        let r = match self.runner() {
            Ok(r) => {
                *self.runner_error.lock().expect("runner error lock") = None;
                r
            }
            Err(e) => {
                let mut g = self.runner_error.lock().expect("runner error lock");
                if g.as_deref() != Some(e.as_str()) {
                    eprintln!("job serve: apps: {e}");
                }
                *g = Some(e);
                return;
            }
        };
        let running = match r.running() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("job serve: apps: cannot list the running add-on commands: {e}");
                return;
            }
        };
        let env = self.env.lock().expect("env lock").clone();
        let mut slots = self.slots.lock().expect("slots lock");
        for w in wants {
            let mut up = running.contains(&w.name);
            let s = slots.entry(w.name.clone()).or_default();
            let spec = (w.command.clone(), w.dir.clone(), w.api);
            if up && !s.started && w.api {
                // left by an earlier run of this server: its port and secret are unknown now, so it cannot be reached; start it afresh
                if let Err(e) = r.stop(&w.name) {
                    eprintln!("job serve: apps: {}: cannot stop the command of an earlier run: {e}", w.name);
                    s.error = Some(e);
                    continue;
                }
                up = false;
                s.last_attempt = 0.0;
            }
            if up && s.started && s.spec != spec {
                // app.toml was edited: the running command is the old one
                match r.stop(&w.name) {
                    Ok(()) => {
                        up = false;
                        s.started = false;
                        s.endpoint = None;
                        s.last_attempt = 0.0;
                    }
                    Err(e) => {
                        eprintln!("job serve: apps: {}: cannot stop the old command: {e}", w.name);
                        s.error = Some(e);
                        continue;
                    }
                }
            }
            if !up && s.started {
                // it was running and is not: it ended by itself, and its last words are the error
                s.started = false;
                s.endpoint = None;
                let e = r.last_words(&w.name);
                eprintln!("job serve: apps: {}: {e}", w.name);
                s.error = Some(e);
            }
            if up && s.error.is_some() && now - s.last_attempt >= 10.0 {
                s.error = None; // it has run for 10 s since its last start
            }
            if w.run && !up {
                if now - s.last_attempt < RESTART_S {
                    continue;
                }
                s.last_attempt = now;
                let started = (|| -> Result<(Option<u16>, String), String> {
                    let secret = new_secret()?;
                    let port = if w.api { Some(free_port()?) } else { None };
                    let data = self.log_dir.with_file_name("apps-data").join(&w.name);
                    std::fs::create_dir_all(&data).map_err(|e| format!("cannot make {}: {e}", data.display()))?;
                    let env = self.with_login_path(&env);
                    r.start(&Unit { name: &w.name, dir: &w.dir, command: &w.command, port, secret: &secret, data: &data, env: &env })?;
                    Ok((port, secret))
                })();
                match started {
                    Ok((port, secret)) => {
                        s.started = true;
                        s.spec = spec;
                        s.endpoint = port.map(|p| (p, secret));
                    }
                    Err(e) => {
                        if s.error.as_deref() != Some(e.as_str()) {
                            eprintln!("job serve: apps: {}: cannot start: {e}", w.name);
                        }
                        s.error = Some(e);
                    }
                }
            } else if !w.run && up {
                if let Err(e) = r.stop(&w.name) {
                    eprintln!("job serve: apps: {}: cannot stop: {e}", w.name);
                    s.error = Some(e);
                } else {
                    s.started = false;
                    s.endpoint = None;
                }
            }
        }
        let known: HashSet<&str> = wants.iter().map(|w| w.name.as_str()).collect();
        for n in running.iter().filter(|n| !known.contains(n.as_str())) {
            if let Err(e) = r.stop(n) {
                eprintln!("job serve: apps: {n}: cannot stop (its app is gone): {e}");
            }
        }
        slots.retain(|n, _| known.contains(n.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        up: Mutex<HashSet<String>>,
        calls: Mutex<Vec<String>>,
        envs: Mutex<Vec<Vec<(String, String)>>>,
        fail: Mutex<Option<String>>,
    }

    impl Runner for Fake {
        fn start(&self, u: &Unit) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("start {}", u.name));
            self.envs.lock().unwrap().push(u.env.to_vec());
            if let Some(e) = self.fail.lock().unwrap().clone() {
                return Err(e);
            }
            self.up.lock().unwrap().insert(u.name.to_string());
            Ok(())
        }
        fn stop(&self, name: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("stop {name}"));
            self.up.lock().unwrap().remove(name);
            Ok(())
        }
        fn running(&self) -> Result<HashSet<String>, String> {
            Ok(self.up.lock().unwrap().clone())
        }
        fn last_words(&self, name: &str) -> String {
            format!("{name} said goodbye")
        }
    }

    fn want(name: &str, run: bool) -> Want {
        Want { name: name.into(), dir: PathBuf::from("/x"), command: vec!["c".into()], api: false, run }
    }

    fn setup() -> (Manager, Arc<Fake>) {
        let d = std::env::temp_dir().join(format!("jobrs-run-{}-{:?}", std::process::id(), std::thread::current().id())).join("apps");
        let m = Manager::new(d, vec![]);
        let f = Arc::new(Fake::default());
        m.set_runner(f.clone());
        (m, f)
    }

    #[test]
    fn a_command_gets_the_login_shells_path() {
        let (mut m, f) = setup();
        let home = crate::core::testutil::scratch("apps-login");
        std::fs::write(home.join(".profile"), "export PATH=/from/profile:/usr/bin:/bin\n").unwrap();
        let home = home.display().to_string();
        m.service_env = Box::new(move |k| match k {
            "HOME" => Some(home.clone()),
            "PATH" => Some("/usr/bin:/bin".into()),
            "SHELL" => Some("/bin/bash".into()),
            _ => None,
        });
        m.tick(&[want("a", true)], 100.0);
        assert_eq!(f.envs.lock().unwrap()[0], [("PATH".to_string(), "/from/profile:/usr/bin:/bin".to_string())]);
    }

    #[test]
    fn starts_when_wanted_stops_when_not() {
        let (m, f) = setup();
        m.tick(&[want("a", true)], 100.0);
        m.tick(&[want("a", true)], 101.0); // already up: nothing
        m.tick(&[want("a", false)], 102.0);
        assert_eq!(*f.calls.lock().unwrap(), ["start a", "stop a"]);
    }

    #[test]
    fn a_command_that_died_waits_before_the_next_start() {
        let (m, f) = setup();
        m.tick(&[want("a", true)], 100.0);
        f.up.lock().unwrap().clear(); // it died
        m.tick(&[want("a", true)], 110.0); // under 30 s: no restart
        m.tick(&[want("a", true)], 131.0);
        assert_eq!(*f.calls.lock().unwrap(), ["start a", "start a"]);
    }

    #[test]
    fn a_failed_start_keeps_its_cause_until_the_command_has_run_for_10_s() {
        let (m, f) = setup();
        *f.fail.lock().unwrap() = Some("boom".into());
        m.tick(&[want("a", true)], 100.0);
        assert_eq!(m.error("a").as_deref(), Some("boom"));
        *f.fail.lock().unwrap() = None;
        m.tick(&[want("a", true)], 140.0); // started
        assert_eq!(m.error("a").as_deref(), Some("boom"));
        m.tick(&[want("a", true)], 151.0); // and still up 11 s later
        assert_eq!(m.error("a"), None);
    }

    #[test]
    fn a_command_whose_app_is_gone_is_stopped() {
        let (m, f) = setup();
        f.up.lock().unwrap().insert("ghost".into());
        m.tick(&[], 100.0);
        assert_eq!(*f.calls.lock().unwrap(), ["stop ghost"]);
    }

    #[test]
    fn systemd_arguments() {
        let r = SystemdRunner { prefix: "jobapp-".into() };
        let a = r.start_args(&Unit { name: "demo", dir: Path::new("/d"), command: &["python3".to_string(), "server.py".to_string()], port: Some(8123), secret: "s3cret", data: Path::new("/st/apps-data/demo"), env: &[("JOB_CORE_URL".to_string(), "http://127.0.0.1:1".to_string())] }).unwrap();
        assert!(a.contains(&"--unit=jobapp-demo".to_string()) && a.contains(&"--setenv=PORT=8123".to_string()) && a.contains(&"--working-directory=/d".to_string()));
        assert!(a.contains(&"--setenv=JOB_CORE_URL=http://127.0.0.1:1".to_string()), "the core's address reaches the command: {a:?}");
        assert!(a.contains(&"--setenv=JOB_APP_SECRET=s3cret".to_string()), "the secret reaches the command: {a:?}");
        assert!(a.contains(&"--setenv=JOB_APP_STATE=/st/apps-data/demo".to_string()), "{a:?}");
        assert!(!a.iter().any(|x| x.starts_with("--slice")), "no slice of the jobs' own");
        assert!(a.windows(2).any(|w| w == ["_supervise", "--watch"]) && a[a.len() - 3..] == ["--", "python3", "server.py"], "{a:?}");
    }

    #[test]
    fn a_command_that_ended_by_itself_keeps_its_last_words_as_the_error() {
        let (m, f) = setup();
        m.tick(&[want("a", true)], 100.0);
        assert_eq!(m.error("a"), None);
        f.up.lock().unwrap().clear(); // it died
        m.tick(&[want("a", true)], 103.0);
        assert_eq!(m.error("a").as_deref(), Some("a said goodbye"));
        m.tick(&[want("a", true)], 140.0); // started again; the error stays until it has run 10 s
        assert_eq!(m.error("a").as_deref(), Some("a said goodbye"));
        m.tick(&[want("a", true)], 151.0);
        assert_eq!(m.error("a"), None);
    }

    #[test]
    fn a_changed_command_is_stopped_and_started_again() {
        let (m, f) = setup();
        m.tick(&[want("a", true)], 100.0);
        let mut w = want("a", true);
        w.command = vec!["other".into()];
        m.tick(&[w], 101.0);
        assert_eq!(*f.calls.lock().unwrap(), ["start a", "stop a", "start a"]);
    }

    #[test]
    fn an_api_command_gets_its_own_port_and_secret_each_start() {
        let (m, f) = setup();
        let mut w = want("a", true);
        w.api = true;
        m.tick(std::slice::from_ref(&w), 100.0);
        let (p1, s1) = m.endpoint("a").expect("an api command has an endpoint");
        assert!(p1 > 1023 && s1.len() == 32);
        f.up.lock().unwrap().clear();
        m.tick(std::slice::from_ref(&w), 103.0);
        assert_eq!(m.endpoint("a"), None, "an ended command has no endpoint");
        m.tick(std::slice::from_ref(&w), 140.0);
        assert_ne!(m.endpoint("a").unwrap().1, s1, "a new secret at each start");
    }

    #[test]
    fn two_servers_have_different_unit_prefixes() {
        let (a, b) = (unit_prefix(Path::new("/s1/apps")), unit_prefix(Path::new("/s2/apps")));
        assert_ne!(a, b);
        assert_eq!(a, unit_prefix(Path::new("/s1/apps")));
        assert!(a.starts_with("jobapp-") || a.starts_with("jobrs-test-app-"));
    }
}
