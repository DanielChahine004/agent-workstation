//! `job install` and `job uninstall` (design section 9, installer).
//!
//! Flow: pick the kind (systemd, launchd, posix) -> answers (`/dev/tty`, else defaults) -> linger check (systemd) -> write
//! `install.json` (the list of every file and folder this run makes) -> write `config.toml` and the unit or plist files ->
//! start the services. `job uninstall` reads `install.json`, stops the services and removes exactly those paths.
//! `--dry-run` writes the files but only prints the calls that would change a live service manager.

use super::args::Parsed;
use super::ctx::{Ctx, Fail, Res};
use crate::core::config::{config_path, real_env, Config, SERVICE_STOP_S};
use crate::core::state::{self, Mode};
use crate::core::units::HostReserve;
use crate::core::Error;
use crate::core::userbus;
use crate::run::proc;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Systemd,
    Launchd,
    Posix,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Systemd => "systemd",
            Kind::Launchd => "launchd",
            Kind::Posix => "posix",
        }
    }
    fn parse(s: &str, what: &str) -> Res<Kind> {
        match s {
            "systemd" => Ok(Kind::Systemd),
            "launchd" => Ok(Kind::Launchd),
            "posix" => Ok(Kind::Posix),
            other => Err(Fail::Msg(format!("job install: {what} {other:?} is not one of systemd, launchd, posix"))),
        }
    }
}

const DASHBOARD_UNIT: &str = "jobs-dashboard.service";
const MEMGUARD_UNIT: &str = "jobs-memguard.service";

/// The unit names of a new install: `jobs-dashboard.service` and `jobs-memguard.service`; under `JOBRS_TEST_UNITS` the prefix is
/// `$JOBRS_TEST_UNIT_PREFIX` (default `jobrs-test-`), so a test never names a live unit.
fn unit_names() -> (String, String) {
    if std::env::var_os(super::ctx::TEST_ENV).is_some_and(|v| !v.is_empty()) {
        let p = real_env("JOBRS_TEST_UNIT_PREFIX").unwrap_or_else(|| "jobrs-test-".into()); // fallback: no custom test prefix means the default one
        return (format!("{p}dashboard.service"), format!("{p}memguard.service"));
    }
    (DASHBOARD_UNIT.into(), MEMGUARD_UNIT.into())
}

/// Whether this run is a test run (scratch units, linked for this login only).
fn test_units() -> bool {
    std::env::var_os(super::ctx::TEST_ENV).is_some_and(|v| !v.is_empty())
}

/// Where `systemctl --user link --runtime` puts a link: the runtime folder of this login, not the user's unit folder.
fn runtime_unit_dir() -> Res<PathBuf> {
    userbus::runtime_dir().map(|d| PathBuf::from(d).join("systemd/user")).ok_or_else(|| Fail::Msg("XDG_RUNTIME_DIR is not set, so scratch units cannot be linked".into()))
}
const DASHBOARD_LABEL: &str = "local.job.dashboard";
const MEMGUARD_LABEL: &str = "local.job.memguard";

// ---------------------------------------------------------------------------------------------------- file texts

/// Quote one word for a systemd unit file: `"..."` with `\`, `"`, `%` and `$` escaped. A control character is an error.
pub fn systemd_quote(s: &str) -> Result<String, Error> {
    if s.chars().any(|c| c.is_control()) {
        return Err(Error::Other(format!("cannot write {s:?} into a unit file: it holds a control character")));
    }
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '%' => o.push_str("%%"),
            '$' => o.push_str("$$"),
            c => o.push(c),
        }
    }
    o.push('"');
    Ok(o)
}

fn size_text(bytes: u64) -> String {
    for (unit, shift) in [("G", 30), ("M", 20), ("K", 10)] {
        if bytes != 0 && bytes.is_multiple_of(1 << shift) {
            return format!("{}{unit}", bytes >> shift);
        }
    }
    bytes.to_string()
}

/// `jobs.slice`: every job together (design section 9).
pub fn slice_text(mem_cap: u64, ncpu: usize, reserve: u32, host: HostReserve) -> String {
    let threads = crate::run::platform::budget_with_fallback(ncpu as u32, reserve, host);
    let (quota, free) = (crate::run::platform::jobs_quota_pct(threads), ncpu - threads as usize);
    format!(
        "[Unit]\nDescription=Shared workload manager jobs (written by job install)\n\n[Slice]\n\
         # Every project gets its own child slice (jobs-<project>.slice) with equal CPUWeight.\nCPUWeight=100\n\
         # All jobs together: CPU time worth {} of {ncpu} hardware threads ({free} stay free).\nCPUQuota={quota}%\n\
         # All jobs together: hard memory cap, no swap, no throttle below the cap.\nMemoryMax={}\nMemorySwapMax=0\nMemoryHigh=infinity\n",
        quota / 100,
        size_text(mem_cap)
    )
}

/// `jobs-.slice.d/50-project-memory.conf`: applies to every per-project slice.
pub fn dropin_text() -> String {
    "# Applies to every per-project slice (jobs-<project>.slice), not to jobs.slice itself (written by job install).\n\
     [Slice]\nMemoryHigh=infinity\nMemoryLow=3G\n"
        .to_string()
}

/// A user service running `job <sub>` with the installing PATH and the resolved config file.
pub fn service_text(desc: &str, exe: &Path, sub: &str, path_env: &str, cfg: &Path, nice: Option<u32>, restart_sec: u32) -> Result<String, Error> {
    let exe_q = systemd_quote(&exe.display().to_string())?;
    let path_q = systemd_quote(&format!("PATH={path_env}"))?;
    let cfg_q = systemd_quote(&format!("JOB_CONFIG={}", cfg.display()))?;
    let nice = match nice {
        Some(n) => format!("Nice={n}\n"),
        // fallback: the memory guard unit sets no Nice value, so its file has no Nice line
        None => String::new(),
    };
    Ok(format!(
        "[Unit]\nDescription={desc}\n\n[Service]\nExecStart={exe_q} {sub}\nEnvironment={path_q}\nEnvironment={cfg_q}\nRestart=always\nRestartSec={restart_sec}\nKillMode=mixed\nTimeoutStopSec={SERVICE_STOP_S}\n{nice}\n[Install]\nWantedBy=default.target\n"
    ))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A launchd agent running `job <sub>`; output goes to `log`.
pub fn plist_text(label: &str, exe: &Path, sub: &str, path_env: &str, cfg: &Path, log: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{}</string>\n  <key>ProgramArguments</key>\n  <array><string>{}</string><string>{sub}</string></array>\n\
         \x20 <key>EnvironmentVariables</key>\n  <dict><key>PATH</key><string>{}</string><key>JOB_CONFIG</key><string>{}</string></dict>\n\
         \x20 <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n  <key>ExitTimeOut</key><integer>{SERVICE_STOP_S}</integer>\n  <key>StandardOutPath</key><string>{}</string>\n  <key>StandardErrorPath</key><string>{}</string>\n</dict>\n</plist>\n",
        xml(label),
        xml(&exe.display().to_string()),
        xml(path_env),
        xml(&cfg.display().to_string()),
        xml(&log.display().to_string()),
        xml(&log.display().to_string())
    )
}

/// `config.toml` from the answers. The text is parsed again by the caller before it is written.
pub fn config_text(a: &Answers) -> String {
    let q = |s: &str| toml::Value::String(s.to_string()).to_string();
    // a new install takes each new release by itself (the user, 18 Dec 2026); the Versions page switches it to "stay"
    let repo = a.update_repo.as_ref().map(|r| format!("update_repo = {}\n", q(r))).unwrap_or_default();  // fallback: no custom update repository means no update_repo line is written
    // fallback: the default host reserve needs no line: the planner works it out the same way
    let host = a.host_reserve.map(|h| format!("host_reserve_threads = {}\n", h.0)).unwrap_or_default();
    format!(
        "# written by job install\nstate_dir = {}\nport = {}\nreserve_threads = {}\nmem_cap = {}\nupdate = \"auto\"\n{host}{repo}",
        q(&a.state_dir.display().to_string()),
        a.port,
        a.reserve,
        q(&size_text(a.mem_cap))
    )
}

/// What `loginctl show-user -p Linger --value` said: Ok(None) = linger is on, Ok(Some(cmd)) = run this to turn it on,
/// Err = stop with this text.
pub fn linger_step(said: &str, user: &str, tty: bool) -> Result<Option<String>, String> {
    let cmd = format!("sudo loginctl enable-linger {user}");
    match said.trim() {
        "yes" => Ok(None),
        "no" if tty => Ok(Some(cmd)),
        "no" => Err(format!("linger is off for {user}, so the services stop when you log out; run `{cmd}`, then run `job install` again")),
        other => Err(format!("loginctl show-user {user} -p Linger said {other:?}, expected yes or no")),
    }
}

// ---------------------------------------------------------------------------------------------------- answers

#[derive(Debug, Clone, PartialEq)]
pub struct Answers {
    pub port: u16,
    pub reserve: u32,
    /// A host reserve other than this machine's default: written as `host_reserve_threads`.
    pub host_reserve: Option<HostReserve>,
    pub mem_cap: u64,
    pub state_dir: PathBuf,
    /// A source repository other than the main one (`install.sh --repo`, JOB_UPDATE_REPO): written as `update_repo`.
    pub update_repo: Option<String>,
}

/// `/dev/tty`, when this process has a controlling terminal.
fn open_tty() -> Result<Option<std::fs::File>, Error> {
    match std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
        Ok(f) => Ok(Some(f)),
        // fallback: no controlling terminal (a pipe, a container build) is the documented case of taking the defaults
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(6) => Ok(None),
        Err(e) => Err(Error::io("open", Path::new("/dev/tty"), e)),
    }
}

fn ask(tty: &mut std::fs::File, question: &str, default: &str) -> Res<String> {
    write!(tty, "{question} [{default}]: ").map_err(|e| Error::io("write", Path::new("/dev/tty"), e))?;
    let mut line = String::new();
    std::io::BufReader::new(&*tty).read_line(&mut line).map_err(|e| Error::io("read", Path::new("/dev/tty"), e))?;
    let t = line.trim();
    Ok(if t.is_empty() { default.to_string() } else { t.to_string() })
}

fn answers(ctx: &Ctx, tty: Option<&mut std::fs::File>) -> Res<Answers> {
    let (port, reserve, cap) = (ctx.cfg.port.to_string(), ctx.cfg.reserve_threads.to_string(), size_text(ctx.cfg.mem_cap()?));
    let (port, reserve, cap) = match tty {
        Some(t) => (ask(t, "dashboard port", &port)?, ask(t, "threads kept free for the machine", &reserve)?, ask(t, "memory cap for all jobs (e.g. 12G)", &cap)?),
        None => (port, reserve, cap),
    };
    let bad = |what: &str, v: &str| Fail::Msg(format!("job install: {what} {v:?} is not valid"));
    Ok(Answers {
        port: match port.parse::<u16>() {
            Ok(n) if n > 0 => n,
            _ => return Err(bad("port", &port)),
        },
        reserve: reserve.parse().map_err(|_| bad("reserved threads", &reserve))?,
        host_reserve: (ctx.cfg.host_reserve != crate::core::config::default_host_reserve()?).then_some(ctx.cfg.host_reserve),
        mem_cap: crate::core::units::typed_size("memory cap", &cap)?,
        state_dir: ctx.cfg.state_dir.clone(),
        update_repo: real_env("JOB_UPDATE_REPO").filter(|r| !r.is_empty()),
    })
}

// ---------------------------------------------------------------------------------------------------- helpers

fn unit_dir(home: &Path) -> PathBuf {
    match real_env("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x).join("systemd/user"),
        None => home.join(".config/systemd/user"),
    }
}

fn path_env() -> Res<String> {
    real_env("PATH").filter(|v| !v.is_empty()).ok_or_else(|| Fail::Msg("job install: PATH is not set, so the services could not find gh, claude or git".into()))
}

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Run `prog args`, or only say so under `--dry-run`.
fn call(dry: bool, prog: &str, args: &[&str]) -> Res<()> {
    call_within(Duration::from_secs(30), dry, prog, args)
}

/// How long a restart of the services may take: their whole stop time, and as long again to start.
const RESTART_LIMIT: Duration = Duration::from_secs(2 * SERVICE_STOP_S);

fn call_within(limit: Duration, dry: bool, prog: &str, args: &[&str]) -> Res<()> {
    let line = format!("{prog} {}", args.join(" "));
    if dry {
        println!("dry-run: would run: {line}");
        return Ok(());
    }
    let mut c = if prog == "systemctl" { userbus::command(prog) } else { std::process::Command::new(crate::core::testrun::program(prog).map_err(Fail::Msg)?) };
    let o = proc::run(c.args(args), Some(limit))?;
    if !o.succeeded() {
        return Err(Fail::Msg(format!("`{line}` failed: {}", o.stderr.trim())));
    }
    Ok(())
}

/// `call`, for undoing a half install: when the service file was never written (`written` = false) a failure means "not loaded",
/// so it is printed, counted in `skipped` and the removal goes on. When the service file is there, a failure stops the run.
fn call_unless_absent(dry: bool, written: bool, prog: &str, args: &[&str], skipped: &mut u32) -> Res<()> {
    match call(dry, prog, args) {
        Err(Fail::Msg(m)) if !written => {
            *skipped += 1;
            println!("not loaded, skipped: {m}");
            Ok(())
        }
        r => r,
    }
}

/// Folders above `path` that do not exist yet, outermost first.
fn missing_dirs(path: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = path.ancestors().take_while(|a| !a.exists() && !a.as_os_str().is_empty()).map(Path::to_path_buf).collect();
    v.reverse();
    v
}

/// What `job install` will write: files in order, and the folders that do not exist yet.
struct Plan {
    files: Vec<(PathBuf, String)>,
    dirs: Vec<PathBuf>,
}

impl Plan {
    fn new() -> Plan {
        Plan { files: vec![], dirs: vec![] }
    }
    fn add(&mut self, path: PathBuf, text: String) {
        if let Some(parent) = path.parent() {
            for d in missing_dirs(parent) {
                if !self.dirs.contains(&d) {
                    self.dirs.push(d);
                }
            }
        }
        self.files.push((path, text));
    }
}

pub fn manifest_path() -> Res<PathBuf> {
    let cfg = config_path(&real_env)?;
    Ok(cfg.with_file_name("install.json"))
}

fn refuse_shadow(cmd: &str) -> Res<()> {
    if state::is_shadow() {
        return Err(Fail::Msg(format!("job {cmd}: refused in shadow mode (read only): it writes config and service files")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------- install

pub fn cmd_install(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    refuse_shadow("install")?;
    let dry = p.flag("dry_run");
    let exe = crate::core::exe::to_run()?;
    let kind = choose_kind(p)?;
    println!("job install: back-end {}{}", kind.name(), if dry { " (dry run: service calls are printed, not made)" } else { "" });
    let manifest = manifest_path()?;
    if manifest.exists() {
        return Err(Fail::Msg(format!("job install: already installed ({} exists); run `job uninstall` first", manifest.display())));
    }

    // nothing is asked unless `--ask`; a terminal that exists is still what lets linger be turned on with sudo (`--yes` is a no-op kept for old scripts)
    let mut term = open_tty()?;
    let have_term = term.is_some();
    if p.flag("ask") && !have_term {
        return Err(Fail::Msg("job install: --ask needs a terminal to ask on, and this run has none; leave --ask out to use the defaults".into()));
    }
    let mut a = answers(ctx, if p.flag("ask") { term.as_mut() } else { None })?;
    let wanted = a.port;
    a.port = free_port(wanted)?;
    if a.port != wanted {
        println!("job install: port {wanted} is in use; the dashboard will use port {} instead", a.port);
    }
    let cfg_text = config_text(&a);
    let cfg_path = config_path(&real_env)?;
    Config::parse(Some(&cfg_text), "the new config.toml", &|n| (n == "HOME").then(|| ctx.home.display().to_string())).map_err(|e| Fail::Msg(format!("job install: the answers do not make a valid config: {e}")))?;

    let mut plan = Plan::new();
    plan.add(cfg_path.clone(), cfg_text);
    let path_env = path_env()?;
    let mut pids: Vec<(String, PathBuf)> = vec![];
    match kind {
        Kind::Systemd => {
            let user = real_env("USER").filter(|u| !u.is_empty()).ok_or_else(|| Fail::Msg("job install: USER is not set".into()))?;
            if !test_units() {
                linger(dry, &user, have_term)?;
            }
            if !dry {
                crate::run::systemd::Systemd::check_support()?;
            }
            let dir = unit_dir(&ctx.home);
            let ncpu = crate::run::platform::ncpu()?;
            plan.add(dir.join("jobs.slice"), slice_text(a.mem_cap, ncpu, a.reserve, ctx.cfg.host_reserve));
            plan.add(dir.join("jobs-.slice.d/50-project-memory.conf"), dropin_text());
            let dash = format!("Workload manager dashboard (http://localhost:{})", a.port);
            let (du, mu) = unit_names();
            let mut du_text = service_text(&dash, &exe, "serve", &path_env, &cfg_path, Some(5), 5)?;
            let mut mu_text = service_text("Memory freeze guard for the jobs slice", &exe, "memguard", &path_env, &cfg_path, None, 2)?;
            if test_units() {
                // a scratch unit starts with the test's own settings (the stub release server, the posix job back-end, ...)
                let mut env = format!("Environment={}\n", systemd_quote(&format!("HOME={}", ctx.home.display()))?);
                for (k, v) in std::env::vars().filter(|(k, _)| (k.starts_with("JOB_") || k.starts_with("JOBS_") || k.starts_with("JOBRS_")) && k != "JOB_CONFIG") {
                    env += &format!("Environment={}\n", systemd_quote(&format!("{k}={v}"))?);
                }
                du_text = du_text.replacen("[Service]\n", &format!("[Service]\n{env}"), 1);
                mu_text = mu_text.replacen("[Service]\n", &format!("[Service]\n{env}"), 1);
            }
            plan.add(dir.join(&du), du_text);
            plan.add(dir.join(&mu), mu_text);
        }
        Kind::Launchd => {
            let dir = ctx.home.join("Library/LaunchAgents");
            let log = |n: &str| a.state_dir.join(format!("{n}.log"));
            plan.add(dir.join(format!("{DASHBOARD_LABEL}.plist")), plist_text(DASHBOARD_LABEL, &exe, "serve", &path_env, &cfg_path, &log("dashboard")));
            plan.add(dir.join(format!("{MEMGUARD_LABEL}.plist")), plist_text(MEMGUARD_LABEL, &exe, "memguard", &path_env, &cfg_path, &log("memguard")));
            for d in missing_dirs(&a.state_dir) {
                if !plan.dirs.contains(&d) {
                    plan.dirs.push(d);
                }
            }
        }
        Kind::Posix => {
            for d in missing_dirs(&a.state_dir) {
                if !plan.dirs.contains(&d) {
                    plan.dirs.push(d);
                }
            }
            for n in ["dashboard", "memguard"] {
                pids.push((n.to_string(), a.state_dir.join(format!("{n}.pid"))));
            }
        }
    }
    for f in plan.files.iter().map(|(f, _)| f).chain(pids.iter().map(|(_, f)| f)) {
        if f.exists() {
            return Err(Fail::Msg(format!("job install: {} exists and was not written by job install; move it away first", f.display())));
        }
    }

    // The list comes first, so a run that stops half way can still be undone.
    let files: Vec<String> = plan.files.iter().map(|(f, _)| f.display().to_string()).collect();
    // Logs and pid files are not config: `job uninstall` removes them only with --purge, and a log that existed before is never listed (the run appends to it).
    let mut purge: Vec<String> = pids.iter().map(|(_, f)| f.display().to_string()).collect();
    if kind != Kind::Systemd {
        purge.extend(["dashboard.log", "memguard.log"].iter().map(|n| a.state_dir.join(n)).filter(|f| !f.exists()).map(|f| f.display().to_string()));
    }
    let dirs: Vec<String> = plan.dirs.iter().map(|d| d.display().to_string()).collect();
    let (du, mu) = unit_names();
    let links: Vec<String> = if kind == Kind::Systemd && test_units() {
        let d = runtime_unit_dir()?;
        vec![d.join(&du).display().to_string(), d.join(&mu).display().to_string()]
    } else {
        vec![]
    };
    let man = json!({"kind": kind.name(), "exe": exe.display().to_string(), "files": files, "purge": purge, "dirs": dirs, "pids": pids.iter().map(|(n, f)| json!({"name": n, "file": f.display().to_string()})).collect::<Vec<_>>(), "units": [du, mu], "runtime_links": links});
    for d in &plan.dirs {
        state::create_dir_all(d)?;
    }
    state::write_atomic(&manifest, serde_json::to_string_pretty(&man).expect("json").as_bytes(), Mode::Default)?;
    for (f, t) in &plan.files {
        state::write_atomic(f, t.as_bytes(), Mode::Default)?;
        println!("wrote {}", f.display());
    }

    match kind {
        Kind::Systemd => {
            call(dry, "systemctl", &["--user", "daemon-reload"])?;
            let (du, mu) = unit_names();
            if test_units() {
                // a scratch unit is linked for this login only and started; the user's own unit folder is not touched
                let dir = unit_dir(&ctx.home);
                for u in [&du, &mu] {
                    call(dry, "systemctl", &["--user", "link", "--runtime", &dir.join(u).display().to_string()])?;
                }
                call(dry, "systemctl", &["--user", "start", &du, &mu])?;
            } else {
                call(dry, "systemctl", &["--user", "enable", "--now", &du, &mu])?;
            }
        }
        Kind::Launchd => {
            let dir = ctx.home.join("Library/LaunchAgents");
            for l in [DASHBOARD_LABEL, MEMGUARD_LABEL] {
                call(dry, "launchctl", &["bootstrap", &format!("gui/{}", uid()), &dir.join(format!("{l}.plist")).display().to_string()])?;
            }
        }
        Kind::Posix => {
            for ((name, pidfile), sub) in pids.iter().zip(["serve", "memguard"]) {
                start_detached(dry, &exe, sub, name, &a.state_dir, &cfg_path, pidfile)?;
            }
            println!("after a restart of this machine or container, start them again: `JOB_BACKEND=posix job serve` and `JOB_BACKEND=posix job memguard`");
        }
    }
    println!("wrote {}", manifest.display());
    let url = format!("http://localhost:{}", a.port);
    let skip_claude = p.flag("no_claude") || real_env("JOB_NO_CLAUDE").is_some_and(|v| v == "1");
    if dry {
        println!("dry-run: would wait for the dashboard and open {url}/#setup in a browser");
        if !skip_claude {
            println!("dry-run: would install Claude Code if it is missing: {}", crate::web::setup::installer_command());
        }
    } else {
        wait_for_port(a.port, &a.state_dir)?;
        if !skip_claude {
            install_claude(&ctx.home);
        }
        if !p.flag("no_open") {
            open_browser(&format!("{url}/#setup"));
        }
    }
    // the last line is the address, so a user (or a script) finds it without reading the rest
    println!("{url}");
    Ok(0)
}

/// `port` when nothing listens there, else the next port that is free (at most 50 further).
fn free_port(port: u16) -> Res<u16> {
    for p in port..=port.saturating_add(50) {
        // fallback: a port that cannot be bound is taken, so the next one is tried; the end of the loop is an error
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return Ok(p);
        }
    }
    Err(Fail::Msg(format!("job install: ports {port} to {} are all in use; free one, or set JOB_PORT", port.saturating_add(50))))
}

/// Install Claude Code with the official installer when it is missing (the same command as the Setup page's Install button).
/// Any failure is one printed line: the workstation install does not fail for it, and the Setup page then shows the button.
fn install_claude(home: &Path) {
    let search = crate::web::setup::Search::system(home);
    if let Some(v) = crate::web::setup::detect(&search).iter().find(|i| i["id"] == "claude" && i["found"] == true) {
        // fallback: a version that cannot be read shows as unknown in the message
        println!("Claude Code is already installed ({})", v["version"].as_str().unwrap_or("version unknown"));
        return;
    }
    if let Err(why) = crate::web::setup::installer_may_run() {
        println!("Claude Code was not installed ({why})");
        return;
    }
    println!("installing Claude Code (Anthropic's official installer; skip it with --no-claude)...");
    let mut cmd = std::process::Command::new("/bin/bash");
    cmd.arg("-c").arg(crate::web::setup::installer_command());
    match proc::run(&mut cmd, Some(Duration::from_secs(300))) {
        Ok(o) if o.succeeded() => println!("Claude Code installed: open a terminal and type `claude` to sign in"),
        // fallback: an installer that printed nothing gets a fixed message in this line
        Ok(o) => println!("Claude Code was not installed ({}); press Install on the Setup page to try again", o.stderr.trim().lines().last().unwrap_or("the installer gave no message")),
        Err(e) => println!("Claude Code was not installed ({e}); press Install on the Setup page to try again"),
    }
}

/// Wait up to 20 s for the dashboard to accept connections on `port`; a dashboard that does not answer is an error naming where to look.
fn wait_for_port(port: u16, state_dir: &Path) -> Res<()> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    for _ in 0..80 {
        // fallback: a refused connection means the dashboard is still starting, so wait; the end of the loop is an error
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(Fail::Msg(format!(
        "job install: installed, but the dashboard did not answer on port {port} within 20 s; see {} (or `journalctl --user -u {DASHBOARD_UNIT}`), or run `job serve` to see the error",
        state_dir.join("dashboard.log").display()
    )))
}

/// Open `url` in the user's browser with the first opener that works. No opener, or one that fails, is not an error (the address is
/// printed last either way); the output says so.
fn open_browser(url: &str) {
    for opener in ["wslview", "xdg-open", "open"] {
        let null = || std::process::Stdio::null();
        let found = match crate::core::testrun::program(opener) {
            Ok(p) => p,
            // fallback: an opener that may not run is skipped, said, and the next one is tried
            Err(e) => {
                eprintln!("job install: {e}");
                continue;
            }
        };
        // fallback: an opener that is not installed is skipped, and the next one is tried
        let Ok(mut child) = std::process::Command::new(found).arg(url).stdin(null()).stdout(null()).stderr(null()).spawn() else {
            continue;
        };
        // a short wait tells a failing opener (no display) from a working one
        std::thread::sleep(Duration::from_millis(300));
        match child.try_wait() {
            Ok(Some(st)) if !st.success() => continue,
            _ => {
                println!("opened {url} with {opener}");
                return;
            }
        }
    }
    println!("no browser could be opened here: open the address below yourself");
}

fn choose_kind(p: &Parsed) -> Res<Kind> {
    if let Some(k) = p.val("kind") {
        return Kind::parse(k, "--kind");
    }
    if cfg!(target_os = "macos") {
        return Ok(Kind::Launchd);
    }
    match real_env("JOB_BACKEND").filter(|v| !v.is_empty()).as_deref() {
        Some("posix") => return Ok(Kind::Posix),
        Some("systemd") => return Ok(Kind::Systemd),
        Some(other) => return Err(Fail::Msg(format!("job install: JOB_BACKEND={other:?} is not posix or systemd"))),
        None => {}
    }
    // a reachable user manager: its socket exists (read only; no service manager call is made)
    let sock = userbus::runtime_dir().map(|r| Path::new(&r).join("systemd/private"));
    Ok(if Path::new("/run/systemd/system").is_dir() && sock.is_some_and(|s| s.exists()) { Kind::Systemd } else { Kind::Posix })
}

fn linger(dry: bool, user: &str, tty: bool) -> Res<()> {
    let show = ["show-user", user, "-p", "Linger", "--value"];
    if dry {
        println!("dry-run: would run: loginctl {}", show.join(" "));
        println!("dry-run: if it says no and a terminal exists: sudo loginctl enable-linger {user} (terminal: {})", if tty { "yes" } else { "no" });
        return Ok(());
    }
    let o = proc::run(std::process::Command::new(crate::core::testrun::program("loginctl").map_err(Fail::Msg)?).args(show), Some(Duration::from_secs(10)))?;
    if !o.succeeded() {
        return Err(Fail::Msg(format!("job install: loginctl show-user failed: {}", o.stderr.trim())));
    }
    match linger_step(&o.stdout, user, tty) {
        Ok(None) => Ok(()),
        Ok(Some(cmd)) => {
            println!("linger is off for {user}; running `{cmd}`");
            let st = std::process::Command::new(crate::core::testrun::program("sudo").map_err(Fail::Msg)?).args(["loginctl", "enable-linger", user]).status().map_err(|e| Error::Other(format!("cannot run sudo: {e}")))?;
            if st.success() {
                Ok(())
            } else {
                Err(Fail::Msg(format!("job install: `{cmd}` failed ({st})")))
            }
        }
        Err(m) => Err(Fail::Msg(format!("job install: {m}"))),
    }
}

fn start_detached(dry: bool, exe: &Path, sub: &str, name: &str, state_dir: &Path, cfg: &Path, pidfile: &Path) -> Res<()> {
    use std::os::unix::process::CommandExt;
    let log = state_dir.join(format!("{name}.log"));
    if dry {
        println!("dry-run: would start detached: {} {sub} (log {}, pid file {})", exe.display(), log.display(), pidfile.display());
        return Ok(());
    }
    let out = state::open_append(&log)?;
    let err = out.try_clone().map_err(|e| Error::io("duplicate", &log, e))?;
    let mut child = std::process::Command::new(crate::core::testrun::program(exe).map_err(Fail::Msg)?)
        .arg(sub)
        .env("JOB_CONFIG", cfg)
        // this install chose posix because no systemd user manager answers, and a started `job serve` would otherwise choose systemd and stop
        .env(crate::run::choose::ENV, "posix")
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0)
        .spawn()
        .map_err(|e| Error::Other(format!("cannot start `job {sub}`: {e}")))?;
    std::thread::sleep(Duration::from_millis(700));
    if let Some(st) = child.try_wait().map_err(|e| Error::Other(format!("cannot check `job {sub}`: {e}")))? {
        // the last lines of its log say why (a failure of a freshly installed dashboard is read here, not in a file to be found)
        let tail = match std::fs::read_to_string(&log) {
            Ok(t) => t.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"),
            Err(e) => format!("(its log cannot be read: {e})"),
        };
        return Err(Fail::Msg(format!("`job {sub}` ended at once ({st}); see {}\n{tail}", log.display())));
    }
    state::write_atomic(pidfile, child.id().to_string().as_bytes(), Mode::Default)?;
    println!("started `job {sub}` (pid {})", child.id());
    Ok(())
}

// ---------------------------------------------------------------------------------------------------- uninstall

pub fn cmd_uninstall(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    refuse_shadow("uninstall")?;
    let dry = p.flag("dry_run");
    let manifest = manifest_path()?;
    let text = std::fs::read_to_string(&manifest).map_err(|e| Fail::Msg(format!("job uninstall: nothing to remove: cannot read {}: {e}", manifest.display())))?;
    let m: Value = serde_json::from_str(&text).map_err(|e| Fail::Msg(format!("job uninstall: {} is damaged: {e}", manifest.display())))?;
    let list = |key: &str| -> Res<Vec<PathBuf>> {
        m[key].as_array().ok_or_else(|| Fail::Msg(format!("job uninstall: {} has no list {key:?}", manifest.display())))?.iter().map(|v| v.as_str().map(PathBuf::from).ok_or_else(|| Fail::Msg(format!("job uninstall: {key:?} in {} holds a non-text entry", manifest.display())))).collect()
    };
    let (files, dirs, purge) = (list("files")?, list("dirs")?, list("purge")?);
    // a switch or rollback that still runs restarts the services; stopping them under it leaves the new memory guard running
    let versions = super::versions::versions_dir(&ctx.cfg, &ctx.home);
    let _switch = if !dry && versions.is_dir() { Some(super::versions::lock_switch(&versions, super::versions::CLI_LOCK_WAIT_S).map_err(|e| Fail::Msg(format!("job uninstall: {e}")))?) } else { None };
    let text_of = |v: &Value, what: &str| -> Res<String> { v.as_str().map(String::from).ok_or_else(|| Fail::Msg(format!("job uninstall: {what} in {} is missing or not text", manifest.display()))) };
    let kind = Kind::parse(&text_of(&m["kind"], "kind")?, "kind in install.json")?;
    println!("job uninstall: back-end {}", kind.name());
    let mut skipped = 0u32;
    match kind {
        Kind::Systemd => {
            let units: Vec<String> = match m["units"].as_array() {
                Some(a) => a.iter().filter_map(|u| u.as_str().map(String::from)).collect(),
                None => vec![DASHBOARD_UNIT.into(), MEMGUARD_UNIT.into()], // fallback: an install made before the manifest listed its units used these two names
            };
            let written = files.iter().any(|f| f.file_name().is_some_and(|n| units.iter().any(|u| n == u.as_str())) && f.exists());
            let links: Vec<PathBuf> = m["runtime_links"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(PathBuf::from)).collect()).unwrap_or_default(); // fallback: a real install has no scratch links
            let mut args: Vec<&str> = vec!["--user", if links.is_empty() { "disable" } else { "stop" }];
            if links.is_empty() {
                args.push("--now");
            }
            args.extend(units.iter().map(String::as_str));
            call_unless_absent(dry, written, "systemctl", &args, &mut skipped)?;
            for l in &links {
                if state::remove_file(l)? {
                    println!("removed {}", l.display());
                }
            }
        }
        Kind::Launchd => {
            for l in [DASHBOARD_LABEL, MEMGUARD_LABEL] {
                let written = files.iter().any(|f| f.file_name().is_some_and(|n| *n == *format!("{l}.plist")) && f.exists());
                call_unless_absent(dry, written, "launchctl", &["bootout", &format!("gui/{}/{l}", uid())], &mut skipped)?;
            }
        }
        Kind::Posix => {
            let pids = m["pids"].as_array().ok_or_else(|| Fail::Msg(format!("job uninstall: {} has no list \"pids\"", manifest.display())))?;
            for e in pids {
                stop_detached(dry, &text_of(&e["name"], "pid name")?, Path::new(&text_of(&e["file"], "pid file")?))?;
            }
        }
    }
    for f in &files {
        if state::remove_file(f)? {
            println!("removed {}", f.display());
        }
    }
    if p.flag("purge") {
        for f in &purge {
            if state::remove_file(f)? {
                println!("removed {}", f.display());
            }
        }
    }
    // the list goes before the folders, because the folder that holds config.toml holds the list too
    state::remove_file(&manifest)?;
    for d in dirs.iter().rev() {
        if state::remove_dir_if_empty(d)? {
            println!("removed {}", d.display());
        }
    }
    if kind == Kind::Systemd {
        call(dry, "systemctl", &["--user", "daemon-reload"])?;
    }
    if skipped > 0 {
        println!("job uninstall: {skipped} service call(s) skipped because the service was not installed or not loaded (the install had stopped half way)");
    }
    Ok(0)
}

pub fn stop_detached(dry: bool, name: &str, pidfile: &Path) -> Res<()> {
    stop_detached_as(dry, name, pidfile, false)
}

/// How long a process has to end after SIGTERM before it gets SIGKILL: longer than the dashboard's longest `stop_grace`.
const TERM_GRACE_S: u64 = SERVICE_STOP_S;
/// The same for the rollback of a failed start, which stops a dashboard that never answered and so holds no request.
const TERM_GRACE_FORCED_S: u64 = 10;

/// Stop the process of `pidfile`: SIGTERM, then SIGKILL after [`TERM_GRACE_S`] seconds. A pid whose command line is not `job serve` or
/// `job memguard` is left alone, unless `force` (the rollback of a failed start kills what it recorded, whatever it became).
pub fn stop_detached_as(dry: bool, name: &str, pidfile: &Path, force: bool) -> Res<()> {
    let text = match std::fs::read_to_string(pidfile) {
        Ok(t) => t,
        // fallback: a process that never started (or was stopped by hand) left no pid file; there is nothing to stop
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", pidfile, e).into()),
    };
    let pid: i32 = text.trim().parse().map_err(|_| Fail::Msg(format!("{} does not hold a pid", pidfile.display())))?;
    let ps = proc::run(std::process::Command::new("/bin/ps").args(["-o", "command=", "-p", &pid.to_string()]), Some(Duration::from_secs(10)))?;
    let cmd = ps.stdout.trim().to_string();
    if cmd.is_empty() {
        println!("`job {name}` (pid {pid}) is not running");
        return Ok(());
    }
    if !force && !(cmd.contains("job") && cmd.split_whitespace().any(|w| w == "serve" || w == "memguard")) {
        println!("pid {pid} is now {cmd:?}, not `job {name}`; left alone");
        return Ok(());
    }
    if dry {
        println!("dry-run: would send SIGTERM to pid {pid} ({cmd})");
        return Ok(());
    }
    let pid = rustix::process::Pid::from_raw(pid).ok_or_else(|| Fail::Msg(format!("bad pid {pid}")))?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).map_err(|e| Error::Other(format!("cannot stop `job {name}` (pid {}): {e}", pid.as_raw_nonzero())))?;
    // the process is gone (its port free) before this returns: a restart starts the new one on the same port
    let t0 = std::time::Instant::now();
    let mut killed = false;
    let grace = if force { TERM_GRACE_FORCED_S } else { TERM_GRACE_S };
    while alive(pid.as_raw_nonzero().get())? {
        if !killed && t0.elapsed() > Duration::from_secs(grace) {
            eprintln!("job: `job {name}` (pid {}) ignored SIGTERM for {grace} s; sending SIGKILL", pid.as_raw_nonzero());
            rustix::process::kill_process(pid, rustix::process::Signal::KILL).map_err(|e| Error::Other(format!("cannot kill `job {name}` (pid {}): {e}", pid.as_raw_nonzero())))?;
            killed = true;
        }
        if t0.elapsed() > Duration::from_secs(grace + 10) {
            return Err(Fail::Msg(format!("`job {name}` (pid {}) did not stop within {} s, even after SIGKILL", pid.as_raw_nonzero(), grace + 10)));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("stopped `job {name}` (pid {})", pid.as_raw_nonzero());
    Ok(())
}

/// Whether process `pid` runs (a zombie, ended but not yet collected, does not).
fn alive(pid: i32) -> Res<bool> {
    let ps = proc::run(std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]), Some(Duration::from_secs(10)))?;
    let st = ps.stdout.trim();
    Ok(!st.is_empty() && !st.starts_with('Z'))
}

/// Whether the services of this install run: posix, each pid file holds a live process started from `m.exe`; systemd, each unit is
/// active. (launchd is not asked.) An error names the first that does not.
pub fn services_up(m: &Manifest) -> Res<()> {
    match m.kind {
        Kind::Posix => {
            for (name, pidfile) in &m.pids {
                let pid = std::fs::read_to_string(pidfile).map_err(|e| Fail::Msg(format!("`job {name}`: cannot read {}: {e}", pidfile.display())))?;
                let ps = proc::run(std::process::Command::new("/bin/ps").args(["-o", "stat=,command=", "-p", pid.trim()]), Some(Duration::from_secs(10)))?;
                let line = ps.stdout.trim();
                if line.is_empty() || line.starts_with('Z') || !line.contains(&m.exe.display().to_string()) {
                    return Err(Fail::Msg(format!("`job {name}` is not running from {}", m.exe.display())));
                }
            }
            Ok(())
        }
        Kind::Systemd => {
            for u in &m.units {
                let o = proc::run(userbus::command("systemctl").args(["--user", "is-active", u]), Some(Duration::from_secs(10)))?;
                if o.stdout.trim() != "active" {
                    return Err(Fail::Msg(format!("the unit {u} is {}", o.stdout.trim())));
                }
            }
            Ok(())
        }
        Kind::Launchd => Ok(()),
    }
}

/// What `install.json` says about the services: the kind, the binary the units start, the pid files of the posix kind.
pub struct Manifest {
    pub kind: Kind,
    pub exe: PathBuf,
    pub pids: Vec<(String, PathBuf)>,
    /// The systemd units (dashboard, memory guard) the install made.
    pub units: Vec<String>,
}

/// `install.json`, or an error saying this machine was not set up with `job install` (so there is no service to restart).
pub fn read_manifest() -> Res<Manifest> {
    let path = manifest_path()?;
    let text = std::fs::read_to_string(&path).map_err(|e| Fail::Msg(format!("not installed with `job install` (cannot read {}: {e}), so there is no dashboard service to switch", path.display())))?;
    let m: Value = serde_json::from_str(&text).map_err(|e| Fail::Msg(format!("{} is damaged: {e}", path.display())))?;
    let text_of = |v: &Value, what: &str| -> Res<String> { v.as_str().map(String::from).ok_or_else(|| Fail::Msg(format!("{}: {what} is missing or not text", path.display()))) };
    let kind = Kind::parse(&text_of(&m["kind"], "kind")?, "kind in install.json")?;
    let exe = PathBuf::from(text_of(&m["exe"], "exe")?);
    let mut pids = vec![];
    for e in m["pids"].as_array().map(Vec::as_slice).unwrap_or_default() { // fallback: a systemd or launchd install lists no pid files
        pids.push((text_of(&e["name"], "pid name")?, PathBuf::from(text_of(&e["file"], "pid file")?)));
    }
    let units = match m["units"].as_array() {
        Some(a) => a.iter().map(|u| u.as_str().map(String::from).ok_or_else(|| Fail::Msg(format!("{}: a unit name is not text", path.display())))).collect::<Res<Vec<_>>>()?,
        // fallback: an install made before the manifest listed its units used these two names
        None => vec![DASHBOARD_UNIT.to_string(), MEMGUARD_UNIT.to_string()],
    };
    Ok(Manifest { kind, exe, pids, units })
}

/// Restart the dashboard and the memory guard through the back-end that installed them; they start `m.exe` again (a link that now
/// points at another version). Running jobs are separate processes and keep running.
pub fn restart_services(m: &Manifest, state_dir: &Path, force: bool) -> Res<()> {
    match m.kind {
        Kind::Systemd => {
            // waits for the restart to finish (no --no-block), so a failed start is an error here
            let mut args = vec!["--user", "restart"];
            args.extend(m.units.iter().map(String::as_str));
            call_within(RESTART_LIMIT, false, "systemctl", &args)
        }
        Kind::Launchd => {
            for l in [DASHBOARD_LABEL, MEMGUARD_LABEL] {
                call_within(RESTART_LIMIT, false, "launchctl", &["kickstart", "-k", &format!("gui/{}/{l}", uid())])?;
            }
            Ok(())
        }
        Kind::Posix => {
            let cfg = config_path(&real_env)?;
            for (name, pidfile) in &m.pids {
                stop_detached_as(false, name, pidfile, force)?;
            }
            for (name, pidfile) in &m.pids {
                let sub = match name.as_str() {
                    "dashboard" => "serve",
                    "memguard" => "memguard",
                    other => return Err(Fail::Msg(format!("install.json lists a process {other:?} that is not the dashboard or the memory guard"))),
                };
                start_detached(false, &m.exe, sub, name, state_dir, &cfg, pidfile)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values: the review of the soft stop (grace default 20 s + 15; only the server gets SIGTERM; a restart may
    /// take longer than a stop).
    #[test]
    fn the_service_gives_the_server_its_stop_time_and_a_restart_waits_longer() {
        let t = service_text("d", Path::new("/job"), "serve", "/x", Path::new("/c"), None, 5).unwrap();
        assert!(t.contains("\nKillMode=mixed\n") && t.contains("\nTimeoutStopSec=35\n"), "{t}");
        assert!(plist_text("l", Path::new("/job"), "serve", "/x", Path::new("/c"), Path::new("/l")).contains("<key>ExitTimeOut</key><integer>35</integer>"));
        assert!(RESTART_LIMIT > Duration::from_secs(35));
    }

    #[test]
    fn quoting_escapes_percent_dollar_and_quote() {
        assert_eq!(systemd_quote("/a b/job").unwrap(), "\"/a b/job\"");
        assert_eq!(systemd_quote("a%b$c\"d\\e").unwrap(), "\"a%%b$$c\\\"d\\\\e\"");
        assert!(systemd_quote("a\nb").is_err());
    }

    #[test]
    fn slice_has_the_cap_and_the_quota() {
        // 24 threads: the larger reserve wins, 24 - 4 = 20, else 24 - 2 = 22
        assert!(slice_text(12 << 30, 24, 2, HostReserve(4)).contains("\nCPUQuota=2000%\n"));
        let t = slice_text(12 << 30, 24, 2, HostReserve(0));
        assert!(t.contains("\nMemoryMax=12G\n") && t.contains("\nCPUQuota=2200%\n") && t.contains("MemorySwapMax=0"), "{t}");
        assert!(slice_text(5, 1, 4, HostReserve(0)).contains("CPUQuota=100%"));
    }

    #[test]
    fn linger_rules() {
        assert_eq!(linger_step("yes\n", "u", false), Ok(None));
        assert_eq!(linger_step("no\n", "u", true), Ok(Some("sudo loginctl enable-linger u".into())));
        assert!(linger_step("no", "u", false).unwrap_err().contains("sudo loginctl enable-linger u"));
        assert!(linger_step("", "u", true).is_err());
    }

    #[test]
    fn config_text_parses_back_to_the_answers() {
        let a = Answers { port: 9001, reserve: 3, host_reserve: None, mem_cap: 6 << 30, state_dir: PathBuf::from("/s/st\"x"), update_repo: None };
        let c = Config::parse(Some(&config_text(&a)), "t", &|n| (n == "HOME").then(|| "/h".to_string())).unwrap();
        assert_eq!((c.port, c.reserve_threads, c.mem_cap_set, c.state_dir), (9001, 3, Some(6 << 30), PathBuf::from("/s/st\"x")));
    }

    #[test]
    fn plist_escapes_xml() {
        let t = plist_text("l", Path::new("/a&b/job"), "serve", "/x:/y<z", Path::new("/c"), Path::new("/l"));
        assert!(t.contains("/a&amp;b/job") && t.contains("/y&lt;z") && t.contains("<string>serve</string>"), "{t}");
    }
}
