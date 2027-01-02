//! "Add a machine" on the Setup page: `POST /api/setup/machine` `{"host","user","password"}` sets up a key login to another machine
//! and lists it for `job run --on` and the Map; `GET /api/setup` shows the machines already listed (`machines_view`).
//!
//! Flow of one add, each step failing with its cause and nothing changed on this PC when a step fails:
//! 1. check host, user and password; derive the name (the host's first label); refuse a name already listed or never allowed;
//! 2. `ssh-keygen` makes `~/.ssh/id_ed25519` when there is none;
//! 3. `ssh-copy-id` installs the public key. The password reaches ssh only through `SSH_ASKPASS`: a helper script that prints the
//!    environment variable `JOB_ADD_MACHINE_PW` of that one child process. The password is in no argument, file or log;
//! 4. `ssh -o BatchMode=yes user@host true` proves the key works;
//! 5. a `Host NAME` block in `~/.ssh/config` (HostName, User) makes NAME an ssh alias everywhere; `ssh NAME true` proves the alias;
//! 6. `[NAME] ssh = "NAME" root = "~/workstation"` is appended to the machines file, and NAME to `cluster_nodes` of config.toml
//!    (comments and other keys kept). The running server's list of Map nodes (`App::nodes`) is updated, so no restart is needed.
//!    A change made to config.toml by hand still needs a restart.

use super::http::{Out, Req};
use super::App;
use crate::core::config::{config_path, real_env, Config};
use crate::run::{on, proc};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most `POST /api/setup/machine` takes.
pub const BODY_MAX: usize = 4096;
/// The longest `ssh-copy-id` may take.
const COPY_S: u64 = 30;
/// The working root written for a new machine.
const ROOT: &str = "~/workstation";
/// The environment variable the askpass helper prints; set on the one `ssh-copy-id` child only.
const PW_VAR: &str = "JOB_ADD_MACHINE_PW";
/// How long a machine's "reachable" answer is reused by the Setup page.
const CHECK_TTL: Duration = Duration::from_secs(30);

/// One add at a time: two adds would write the same files.
static ADDING: Mutex<()> = Mutex::new(());

/// A refusal: the HTTP code and its cause.
type Refusal = (u16, String);

fn bad(m: impl Into<String>) -> Refusal {
    (400, m.into())
}
fn conflict(m: impl Into<String>) -> Refusal {
    (409, m.into())
}
fn failed(m: impl Into<String>) -> Refusal {
    (502, m.into())
}

pub fn valid_host(h: &str) -> Result<(), String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9]([A-Za-z0-9._-]*[A-Za-z0-9])?$").expect("fixed pattern"));
    if h.len() > 253 || !re.is_match(h) || h.contains("..") {
        return Err(format!("the address {h:?} is not a machine name or IPv4 address (letters, digits, '.', '-' and '_' only; no spaces or quotes; not starting with '-')"));
    }
    Ok(())
}

pub fn valid_user(u: &str) -> Result<(), String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9._-]{0,63}$").expect("fixed pattern"));
    if !re.is_match(u) {
        return Err(format!("the user name {u:?} is not valid (letters, digits, '.', '-' and '_' only; up to 64; no spaces or quotes; not starting with '-')"));
    }
    Ok(())
}

pub fn valid_password(p: &str) -> Result<(), String> {
    if p.is_empty() {
        return Err("the password is empty".into());
    }
    if p.len() > 256 || p.chars().any(char::is_control) {
        return Err("the password is longer than 256 characters or holds a control character".into());
    }
    Ok(())
}

/// The machine's name: the host's first label (before the first '.'). An IPv4 address has no name, so its dots become dashes with `ip-` in front.
pub fn machine_name(host: &str) -> String {
    let first = host.split('.').next().expect("split gives one piece");
    if first.chars().all(|c| c.is_ascii_digit()) { format!("ip-{}", host.replace('.', "-")) } else { first.to_string() }
}

fn read_opt(p: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(p) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

/// Write `text` to `p` through a temporary file in the same folder (the old mode is kept; a new file gets `mode`).
fn write_text(p: &Path, text: &str, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = p.parent().ok_or_else(|| format!("{} has no folder", p.display()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let mode = std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777).unwrap_or(mode); // fallback: a new file has no mode to keep, so it gets the given one
    let tmp = dir.join(format!(".{}.tmp{}", p.file_name().and_then(|n| n.to_str()).unwrap_or("file"), std::process::id())); // fallback: a path with no file name only changes the temporary file's name
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(|e| format!("cannot set the mode of {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("cannot replace {}: {e}", p.display()))
}

/// Put a file back as it was (None: it did not exist).
fn restore(p: &Path, old: &Option<String>) -> Result<(), String> {
    match old {
        Some(t) => write_text(p, t, 0o600),
        None => std::fs::remove_file(p).map_err(|e| format!("cannot remove {}: {e}", p.display())),
    }
}

/// Whether an ssh config already has a `Host` line naming `name`.
fn ssh_config_names(text: &str, name: &str) -> bool {
    text.lines().any(|l| {
        let mut w = l.split_whitespace();
        w.next().is_some_and(|k| k.eq_ignore_ascii_case("host")) && w.any(|x| x.eq_ignore_ascii_case(name))
    })
}

/// `text` with the block that makes `name` an ssh alias for `user@host` added.
pub fn ssh_config_with(text: &str, name: &str, host: &str, user: &str) -> Result<String, String> {
    if ssh_config_names(text, name) {
        return Err(format!("~/.ssh/config already has a Host {name}; remove it or add the machine by hand"));
    }
    let sep = if text.is_empty() || text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
    Ok(format!("{text}{sep}Host {name}\n  HostName {host}\n  User {user}\n"))
}

/// `text` (a machines file) with the machine added.
pub fn machines_with(text: &str, name: &str) -> String {
    let sep = if text.is_empty() || text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
    format!("{text}{sep}[{name}]\nssh = \"{name}\"\nroot = \"{ROOT}\"\n")
}

/// `text` (config.toml) with `name` added to `cluster_nodes`; every other key and comment stays as written.
pub fn config_with_node(text: &str, name: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("config.toml is not valid TOML: {e}"))?;
    match doc.get_mut("cluster_nodes") {
        None => doc["cluster_nodes"] = toml_edit::value(toml_edit::Array::from_iter([name])),
        Some(item) => {
            let arr = item.as_array_mut().ok_or("cluster_nodes in config.toml is not a list")?;
            if !arr.iter().any(|v| v.as_str() == Some(name)) {
                arr.push(name);
            }
        }
    }
    Ok(doc.to_string())
}

/// The last lines a program said, joined, up to 400 characters.
fn said(o: &proc::Out) -> String {
    let s: String = o.stderr.lines().chain(o.stdout.lines()).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let s: String = s.chars().take(400).collect();
    if s.is_empty() { "no message".into() } else { s }
}

/// `ssh -o BatchMode=yes TARGET true` succeeded (a key login works).
fn ssh_true(target: &str, home: &Path, connect_s: u64) -> Result<(), String> {
    let mut c = Command::new(crate::core::testrun::program("ssh")?);
    c.args(["-o", "BatchMode=yes", "-o", &format!("ConnectTimeout={connect_s}"), "-o", "StrictHostKeyChecking=accept-new", target, "true"]).env("HOME", home);
    let o = proc::run(&mut c, Some(Duration::from_secs(connect_s + 10))).map_err(|e| e.to_string())?;
    if o.succeeded() { Ok(()) } else { Err(said(&o)) }
}

/// A folder holding the askpass helper; removed on drop. The helper holds no password: it prints the environment variable.
struct Askpass {
    dir: PathBuf,
}

impl Askpass {
    fn new(under: &Path) -> Result<Askpass, String> {
        use std::os::unix::fs::DirBuilderExt;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos()); // fallback: a clock before 1970 only changes the folder's name
        let dir = under.join(format!("askpass-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let a = Askpass { dir };
        let f = a.script();
        // ssh runs this at once, while the server's other threads start processes of their own
        crate::core::exe::write_exe(&f, format!("#!/bin/sh\nprintf '%s\\n' \"${PW_VAR}\"\n"), 0o700)?;
        Ok(a)
    }
    fn script(&self) -> PathBuf {
        self.dir.join("askpass.sh")
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("job serve: add machine: cannot remove {}: {e}", self.dir.display());
        }
    }
}

/// Everything a good request has been checked against before the first change.
struct Plan {
    host: String,
    user: String,
    name: String,
    machines_file: PathBuf,
    config_file: PathBuf,
    ssh_config: PathBuf,
    key: PathBuf,
}

fn plan(app: &App, host: &str, user: &str, password: &str) -> Result<Plan, Refusal> {
    valid_host(host).map_err(bad)?;
    valid_user(user).map_err(bad)?;
    valid_password(password).map_err(bad)?;
    let name = machine_name(host);
    let cfg = &app.ctx.cfg;
    if cfg.never_on.iter().any(|n| n.eq_ignore_ascii_case(&name) || n.eq_ignore_ascii_case(host)) {
        return Err(conflict(format!("{name:?} is never allowed (it banned this PC)")));
    }
    if real_env("JOB_CLUSTER_NODES").is_some() {
        return Err(conflict("JOB_CLUSTER_NODES is set in the server's environment, so config.toml's cluster_nodes would be ignored; unset it first"));
    }
    let machines_file = cfg.machines_file.clone();
    if read_opt(&machines_file).map_err(conflict)?.is_some() {
        let known = on::load_machines(&machines_file, &cfg.never_on).map_err(|e| conflict(e.to_string()))?;
        if known.iter().any(|m| m.name == name) {
            return Err(conflict(format!("a machine called {name:?} is already listed")));
        }
    }
    let config_file = config_path(&real_env).map_err(|e| conflict(e.to_string()))?;
    let cfg_text = read_opt(&config_file).map_err(conflict)?.unwrap_or_default(); // fallback: no config.toml yet means an empty one, which this add creates
    config_with_node(&cfg_text, &name).map_err(conflict)?;
    let ssh_dir = app.ctx.home.join(".ssh");
    let ssh_config = ssh_dir.join("config");
    let ssh_text = read_opt(&ssh_config).map_err(conflict)?.unwrap_or_default(); // fallback: no ssh config yet means an empty one, which this add creates
    ssh_config_with(&ssh_text, &name, host, user).map_err(conflict)?;
    Ok(Plan { host: host.into(), user: user.into(), name, machines_file, config_file, ssh_config, key: ssh_dir.join("id_ed25519") })
}

fn ensure_key(p: &Plan, home: &Path) -> Result<(), Refusal> {
    use std::os::unix::fs::DirBuilderExt;
    if p.key.exists() && p.key.with_extension("pub").exists() {
        return Ok(());
    }
    if p.key.exists() {
        return Err(conflict(format!("{} exists but {}.pub does not; make the public key with `ssh-keygen -y -f {}`", p.key.display(), p.key.display(), p.key.display())));
    }
    let dir = p.key.parent().expect("the key is in ~/.ssh");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| failed(format!("cannot make {}: {e}", dir.display())))?;
    let mut c = Command::new(crate::core::testrun::program("ssh-keygen").map_err(failed)?);
    c.args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&p.key).env("HOME", home);
    let o = proc::run(&mut c, Some(Duration::from_secs(30))).map_err(|e| failed(format!("cannot make the ssh key: {e}")))?;
    if !o.succeeded() {
        return Err(failed(format!("ssh-keygen failed: {}", said(&o))));
    }
    Ok(())
}

fn copy_key(app: &App, p: &Plan, password: &str) -> Result<(), Refusal> {
    let helper = Askpass::new(app.ctx.state.dir()).map_err(failed)?;
    let mut c = Command::new(crate::core::testrun::program("ssh-copy-id").map_err(failed)?);
    c.arg("-i").arg(p.key.with_extension("pub"));
    c.args(["-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10", "-o", "NumberOfPasswordPrompts=1"]);
    c.arg(format!("{}@{}", p.user, p.host));
    c.env("SSH_ASKPASS", helper.script()).env("SSH_ASKPASS_REQUIRE", "force").env("HOME", &app.ctx.home).env(PW_VAR, password);
    if real_env("DISPLAY").is_none_or(|d| d.is_empty()) {
        c.env("DISPLAY", "none:0"); // an old ssh runs the askpass helper only when DISPLAY is set
    }
    let o = proc::run(&mut c, Some(Duration::from_secs(COPY_S))).map_err(|e| failed(format!("could not copy the key to {}@{}: {e}", p.user, p.host)))?;
    if !o.succeeded() {
        return Err(failed(format!("could not copy the key to {}@{}: {}", p.user, p.host, said(&o))));
    }
    Ok(())
}

/// Do the add; Ok is the machine's name.
fn add(app: &App, host: &str, user: &str, password: &str) -> Result<String, Refusal> {
    let _one = ADDING.lock().unwrap_or_else(|e| e.into_inner()); // fallback: a panic in an earlier add leaves nothing half done that this add needs
    let home = &app.ctx.home;
    let p = plan(app, host, user, password)?;
    ensure_key(&p, home)?;
    copy_key(app, &p, password)?;
    ssh_true(&format!("{user}@{host}"), home, 10).map_err(|e| failed(format!("the key was copied but ssh {user}@{host} still does not log in: {e}")))?;
    // from here each file written is put back if a later step fails
    let ssh_old = read_opt(&p.ssh_config).map_err(failed)?;
    let ssh_new = ssh_config_with(ssh_old.as_deref().unwrap_or(""), &p.name, host, user).map_err(conflict)?; // fallback: no ssh config yet means an empty one, which this add creates
    write_text(&p.ssh_config, &ssh_new, 0o600).map_err(failed)?;
    let undo_ssh = |why: String| -> Refusal {
        match restore(&p.ssh_config, &ssh_old) {
            Ok(()) => failed(why),
            Err(e) => failed(format!("{why}; and {} could not be put back: {e}", p.ssh_config.display())),
        }
    };
    if let Err(e) = ssh_true(&p.name, home, 10) {
        return Err(undo_ssh(format!("ssh {} does not log in through the new ~/.ssh/config entry: {e}", p.name)));
    }
    let m_old = match read_opt(&p.machines_file) {
        Ok(t) => t,
        Err(e) => return Err(undo_ssh(e)),
    };
    let c_old = match read_opt(&p.config_file) {
        Ok(t) => t,
        Err(e) => return Err(undo_ssh(e)),
    };
    let m_new = machines_with(m_old.as_deref().unwrap_or(""), &p.name); // fallback: no machines file yet means an empty one, which this add creates
    let c_new = match config_with_node(c_old.as_deref().unwrap_or(""), &p.name) { // fallback: no config.toml yet means an empty one, which this add creates
        Ok(t) => t,
        Err(e) => return Err(undo_ssh(e)),
    };
    if let Err(e) = Config::parse(Some(&c_new), "the new config.toml", &real_env) {
        return Err(undo_ssh(format!("the new config.toml would not be valid: {e}")));
    }
    if let Err(e) = write_text(&p.machines_file, &m_new, 0o644) {
        return Err(undo_ssh(e));
    }
    if let Err(e) = write_text(&p.config_file, &c_new, 0o644) {
        let back = restore(&p.machines_file, &m_old);
        return Err(undo_ssh(match back {
            Ok(()) => e,
            Err(b) => format!("{e}; and {} could not be put back: {b}", p.machines_file.display()),
        }));
    }
    let mut nodes = app.nodes.write().expect("the nodes list lock");
    if !nodes.contains(&p.name) {
        nodes.push(p.name.clone());
    }
    Ok(p.name)
}

/// `POST /api/setup/machine`. The Host and CSRF checks have passed (routes.rs). The password is never written to a log, file or argument.
pub fn post(app: &App, req: &Req) -> Out {
    let v: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => return Out::text(400, &format!("bad JSON: {e}")),
    };
    let field = |k: &str| v[k].as_str().map(|s| s.trim_end_matches(['\r', '\n']).to_string());
    let (Some(host), Some(user), Some(password)) = (field("host"), field("user"), v["password"].as_str().map(String::from)) else {
        return Out::text(400, "the request needs host, user and password as text");
    };
    if v.as_object().is_none_or(|o| o.len() != 3) {
        return Out::text(400, "the request is exactly host, user and password");
    }
    match add(app, host.trim(), user.trim(), &password) {
        Ok(name) => {
            app.wake();
            Out::json(200, &json!({"name": name, "message": format!("Added {name}; it shows on the Map.")}))
        }
        Err((code, why)) => {
            eprintln!("job serve: setup machine {host}: {why}");
            Out::text(code, &why)
        }
    }
}

struct Check {
    at: Option<Instant>,
    result: Option<Result<(), String>>,
    running: bool,
}

static CHECKS: Mutex<Option<HashMap<String, Check>>> = Mutex::new(None);

/// The listed machines for `GET /api/setup`: `{machines: [{name, state}], machines_error}`. `state` is "reachable", the ssh error, or
/// "checking" until the first check ends. A check (`ssh -o BatchMode=yes ALIAS true`) runs in a thread, at most once per 30 s per machine.
pub fn machines_view(app: &App) -> Value {
    let file = &app.ctx.cfg.machines_file;
    match read_opt(file) {
        Ok(None) => return json!({"machines": [], "machines_error": null}),
        Err(e) => return json!({"machines": [], "machines_error": e}),
        Ok(Some(_)) => {}
    }
    let list = match on::load_machines(file, &app.ctx.cfg.never_on) {
        Ok(l) => l,
        Err(e) => return json!({"machines": [], "machines_error": e.to_string()}),
    };
    let mut guard = CHECKS.lock().unwrap_or_else(|e| e.into_inner()); // fallback: a panic in a check thread leaves the map usable
    let map = guard.get_or_insert_with(HashMap::new);
    let mut out = Vec::new();
    for m in list {
        let key = format!("{}|{}", file.display(), m.ssh);
        let c = map.entry(key.clone()).or_insert(Check { at: None, result: None, running: false });
        if !c.running && c.at.is_none_or(|t| t.elapsed() > CHECK_TTL) {
            c.running = true;
            let (ssh, home) = (m.ssh.clone(), app.ctx.home.clone());
            std::thread::spawn(move || {
                let r = ssh_true(&ssh, &home, 5);
                let mut g = CHECKS.lock().unwrap_or_else(|e| e.into_inner()); // fallback: a panic in another check leaves the map usable
                if let Some(c) = g.as_mut().and_then(|m| m.get_mut(&key)) {
                    *c = Check { at: Some(Instant::now()), result: Some(r), running: false };
                }
            });
        }
        let state = match &c.result {
            None => "checking".to_string(),
            Some(Ok(())) => "reachable".to_string(),
            Some(Err(e)) => e.clone(),
        };
        out.push(json!({"name": m.name, "state": state, "ok": matches!(c.result, Some(Ok(())))}));
    }
    json!({"machines": out, "machines_error": null})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_users_and_passwords_are_checked() {
        for h in ["macbook-air", "macbook-air.local", "192.168.1.5", "a", "Box_1.lan"] {
            assert!(valid_host(h).is_ok(), "{h}");
        }
        for h in ["", "-oProxyCommand=x", "a b", "a'b", "a\"b", "a;b", "a$(x)", "a..b", ".a", "a.", "::1", "a/b", "h\nost", "-a"] {
            assert!(valid_host(h).is_err(), "{h:?}");
        }
        for u in ["daniel", "a.b-c_d", "_svc", "u1"] {
            assert!(valid_user(u).is_ok(), "{u}");
        }
        for u in ["", "-x", "a b", "a'b", "a@b", "a\"", &"u".repeat(65)] {
            assert!(valid_user(u).is_err(), "{u:?}");
        }
        assert!(valid_password("p w'\"$x").is_ok());
        for p in ["", "a\nb", "a\0b", &"p".repeat(257)] {
            assert!(valid_password(p).is_err(), "{p:?}");
        }
    }

    #[test]
    fn the_name_is_the_first_label_and_an_address_gets_a_dashed_name() {
        assert_eq!(machine_name("macbook-air.local"), "macbook-air");
        assert_eq!(machine_name("box"), "box");
        assert_eq!(machine_name("192.168.1.5"), "ip-192-168-1-5");
    }

    #[test]
    fn the_machines_file_gets_the_machine_and_load_machines_reads_it_back() {
        let d = crate::core::testutil::scratch("addm_machines");
        let f = d.join("machines.toml");
        let t = machines_with("", "box");
        std::fs::write(&f, &t).unwrap();
        let t2 = machines_with(&t, "other");
        std::fs::write(&f, &t2).unwrap();
        let ms = on::load_machines(&f, &[]).unwrap();
        assert_eq!(ms.iter().map(|m| (m.name.as_str(), m.ssh.as_str(), m.root.as_str())).collect::<Vec<_>>(), [("box", "box", "~/workstation"), ("other", "other", "~/workstation")]);
        let kept = machines_with("# mine\n[node-a]\nssh = \"node-a\"\nroot = \"~/w\"", "box");
        assert!(kept.starts_with("# mine\n[node-a]"), "{kept}");
        std::fs::write(&f, kept).unwrap();
        assert_eq!(on::load_machines(&f, &[]).unwrap().len(), 2);
    }

    #[test]
    fn config_keeps_its_comments_and_keys_and_gets_the_node_once() {
        let src = "# my config\nport = 8765  # the port\ncluster_label = \"LAB\"\n\n[project_aliases]\nold = \"new\"\n";
        let t = config_with_node(src, "box").unwrap();
        assert!(t.contains("# my config") && t.contains("port = 8765  # the port") && t.contains("old = \"new\""), "{t}");
        let c = Config::parse(Some(&t), "t", &|n| (n == "HOME").then(|| "/h".to_string())).unwrap();
        assert_eq!((c.cluster_nodes.clone(), c.cluster_label.as_str(), c.project_aliases.len()), (vec!["box".to_string()], "LAB", 1));
        let t2 = config_with_node(&t, "other").unwrap();
        let t3 = config_with_node(&t2, "box").unwrap();
        let c = Config::parse(Some(&t3), "t", &|n| (n == "HOME").then(|| "/h".to_string())).unwrap();
        assert_eq!(c.cluster_nodes, ["box", "other"]);
        assert_eq!(config_with_node("", "box").unwrap().trim(), "cluster_nodes = [\"box\"]");
        assert!(config_with_node("cluster_nodes = \"a\"\n", "box").unwrap_err().contains("not a list"));
        assert!(config_with_node("x = [", "box").unwrap_err().contains("not valid TOML"));
    }

    #[test]
    fn the_ssh_config_gets_one_host_block_and_refuses_a_name_it_has() {
        let t = ssh_config_with("Host node-a\n  HostName c\n", "box", "box.local", "me").unwrap();
        assert_eq!(t, "Host node-a\n  HostName c\n\nHost box\n  HostName box.local\n  User me\n");
        assert_eq!(ssh_config_with("", "box", "h", "u").unwrap(), "Host box\n  HostName h\n  User u\n");
        assert!(ssh_config_with(&t, "box", "x", "y").unwrap_err().contains("already has a Host box"));
        assert!(ssh_config_with("host a BOX\n", "box", "x", "y").is_err());
        assert!(ssh_config_with("Host *\n", "box", "x", "y").is_ok());
    }

    #[test]
    fn the_askpass_helper_holds_no_password_and_goes_away() {
        let d = crate::core::testutil::scratch("addm_askpass");
        let dir = {
            let a = Askpass::new(&d).unwrap();
            let body = std::fs::read_to_string(a.script()).unwrap();
            assert!(body.contains(PW_VAR) && !body.contains("s3cret"), "{body}");
            let o = Command::new(a.script()).env(PW_VAR, "s3 cret'\"$x").output().unwrap();
            assert_eq!(String::from_utf8_lossy(&o.stdout), "s3 cret'\"$x\n");
            a.dir.clone()
        };
        assert!(!dir.exists());
    }

    #[test]
    fn a_failed_write_is_put_back() {
        let d = crate::core::testutil::scratch("addm_restore");
        let f = d.join("sub/file");
        write_text(&f, "one", 0o600).unwrap();
        write_text(&f, "two", 0o600).unwrap();
        restore(&f, &Some("one".into())).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one");
        restore(&f, &None).unwrap();
        assert!(!f.exists());
    }
}
