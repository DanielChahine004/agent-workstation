//! Starting the session and watching it start (job.py `sg_clean_env`, `sg_newest_binary`, `sg_wsl_argv`, `sg_launch`, `sg_find_link`,
//! `sg_watch`). A WSL session runs under `systemd-run --user --scope` in a tmux session, so a dashboard restart (which ends its own
//! control group) does not end it; a Windows session is a cmd.exe window running PowerShell.

use super::{err, validate, GoPaths, Hooks, SgError, Store};
use crate::core::{loginenv, userbus};
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub const WIN_TITLE: &str = "Claude session";
pub const TRUST_S: f64 = 20.0;
pub const LINK_S: f64 = 60.0;

/// The PowerShell script a Windows start runs; the name and the prompt reach it through files, never on the command line.
pub const GO_PS1: &str = r#"param([string]$NameFile, [string]$Model, [string]$Mode, [string]$PromptFile, [string]$Dir, [switch]$Auto)
# a session that started by itself carries the mark, into WSL too
if ($Auto) { $env:JOB_AUTO_SESSION = "1"; $env:WSLENV = "JOB_AUTO_SESSION/u:$env:WSLENV" }
Set-Location -LiteralPath $Dir
$Name = (Get-Content -Raw -Encoding UTF8 -LiteralPath $NameFile).Trim()
$a = @("--remote-control=$Name", '--model', $Model, '--permission-mode', $Mode)
if ($PromptFile) {
  $p = Get-Content -Raw -Encoding UTF8 -LiteralPath $PromptFile
  $p = [regex]::Replace($p, '(\\*)"', '$1$1\"')   # Windows PowerShell 5.1 passes quotes to a program unescaped
  $p = [regex]::Replace($p, '(\\+)$', '$1$1')
  $a += $p
}
& "$env:USERPROFILE\.local\bin\claude.exe" @a
"#;

fn bin_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(\d+\.\d+\.\d+)-[0-9a-f]+$").expect("fixed pattern"))
}

/// The environment of a process the card starts, as `(name, value)`.
pub type Env = Vec<(String, String)>;

/// What the start runs its commands with and the base of what the started Claude sees: no `CLAUDE_*` from the dashboard. HOME, PATH
/// and USER come from the dashboard; LANG and TERM are fixed (a systemd service has no TERM, and tmux gives the session its own
/// terminal). [`launch`] gives the session the login shell's PATH and XDG_RUNTIME_DIR on top.
pub fn clean_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Env, SgError> {
    let mut env = vec![];
    for k in ["HOME", "PATH", "USER"] {
        match get(k) {
            Some(v) => env.push((k.to_string(), v)),
            None => return err(500, format!("cannot build a clean environment: {k} is not set in the dashboard's environment")),
        }
    }
    env.push(("LANG".into(), "C.UTF-8".into()));
    env.push(("TERM".into(), "xterm-256color".into()));
    // the classic renderer: the fullscreen one asks "Try the new fullscreen renderer?" in a terminal nobody watches, and the session waits
    env.push(("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN".into(), "1".into()));
    Ok(env)
}

/// Path of the newest Claude binary: a file named VERSION-HEX (`2.1.345-0cb6427fc088`), executable, starting with the ELF magic.
pub fn newest_binary(dir: &Path) -> Result<PathBuf, SgError> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let names = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>(), // fallback: a folder entry that cannot be read is left out of the version list
        // Python says `e.strerror`: the OS text without Rust's ` (os error N)` suffix
        Err(e) => return err(500, format!("no Claude binary: cannot read {} ({})", dir.display(), e.to_string().split(" (os error").next().expect("a split yields a first piece"))),
    };
    let mut best: Option<(Vec<u64>, String)> = None;
    for n in names {
        let Some(c) = bin_re().captures(&n) else { continue };
        let f = dir.join(&n);
        let Ok(meta) = std::fs::metadata(&f) else { continue }; // fallback: Python does the same: an entry that cannot be read is not a binary
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let mut magic = [0u8; 4];
        if std::fs::File::open(&f).and_then(|mut h| h.read_exact(&mut magic)).is_err() || magic != *b"\x7fELF" { // fallback: a file that cannot be read or is not an ELF binary is not the Claude binary
            continue;
        }
        let v: Vec<u64> = c[1].split('.').map(|x| x.parse().expect("digits")).collect();
        if best.as_ref().is_none_or(|b| v > b.0) {
            best = Some((v, n));
        }
    }
    match best {
        Some((_, n)) => Ok(dir.join(n)),
        None => err(500, format!("no Claude binary in {} (needs an executable ELF file named like 2.1.345-0cb6427fc088)", dir.display())),
    }
}

pub fn binary_version(path: &Path) -> String {
    let n = path.file_name().expect("a binary has a name").to_string_lossy().into_owned();
    bin_re().captures(&n).map(|c| c[1].to_string()).expect("the name was matched when the binary was chosen")
}

/// What a WSL start would run now: `{"version"}` or `{"error"}`, for the card.
pub fn wsl_cli(dir: &Path) -> Value {
    match newest_binary(dir) {
        Ok(p) => json!({"version": binary_version(&p)}),
        Err(e) => json!({"error": e.msg}),
    }
}

/// The tmux command as an argv list; the prompt is one element, never parsed by a shell.
pub fn wsl_argv(rec: &Value, binary: &str, env: &Env) -> Vec<String> {
    let g = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let id = g("id");
    let mut inner: Vec<String> = vec!["env".into(), "-i".into()];
    inner.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    if super::super::agents::text::truthy(rec.get("auto_started")) {
        inner.push(format!("{}=1", super::AUTO_ENV));
    }
    inner.extend([binary.to_string(), format!("--remote-control={}", g("title")), "--model".into(), g("model"), "--permission-mode".into(), g("mode")]);
    if !g("prompt").is_empty() {
        inner.push(g("prompt"));
    }
    // in its own systemd scope: the dashboard's unit stops every process in its cgroup, so a restart would end the session
    let mut argv: Vec<String> = ["systemd-run", "--user", "--scope", "--quiet"].map(String::from).to_vec();
    argv.extend([format!("--unit=claude-go-{id}"), "--".into(), "tmux".into(), "new-session".into(), "-d".into(), "-s".into(), format!("go-{id}"), "-c".into(), g("dir"), "--".into()]);
    argv.extend(inner);
    argv
}

/// Runs the commands of a start; a recorder in tests.
pub trait Runner: Send + Sync {
    /// Run to the end: `(exit code, stdout, stderr)`. `env` is the whole environment of the child.
    fn run(&self, argv: &[String], env: &Env, timeout_s: u64) -> std::io::Result<(i32, String, String)>;
    /// Start and leave running, stdio detached, in its own session.
    fn spawn_detached(&self, argv: &[String], cwd: &Path) -> std::io::Result<()>;
}

pub struct RealRunner;

/// What this runner starts is a Claude session (through tmux or PowerShell, whose command lines name the installed `claude`), so a
/// test never uses it: it gives its own [`Runner`] or hooks.
fn no_session_under_test() -> std::io::Result<()> {
    if crate::core::testrun::under_test() {
        return Err(std::io::Error::other("a test starts no real Claude session: give the app its own go_hooks, or launch a stand-in Runner"));
    }
    Ok(())
}

impl Runner for RealRunner {
    fn run(&self, argv: &[String], env: &Env, timeout_s: u64) -> std::io::Result<(i32, String, String)> {
        no_session_under_test()?;
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]).env_clear().envs(env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn()?;
        let start = std::time::Instant::now();
        loop {
            if let Some(st) = child.try_wait()? {
                let out = child.wait_with_output()?;
                return Ok((st.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())); // fallback: a child ended by a signal has no code; -1 reads as failure
            }
            if start.elapsed().as_secs() >= timeout_s {
                child.kill()?;
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{} did not finish within {timeout_s} s", argv[0])));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn spawn_detached(&self, argv: &[String], cwd: &Path) -> std::io::Result<()> {
        use std::os::unix::process::CommandExt;
        no_session_under_test()?;
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // a session of its own: the window outlives this process
        unsafe {
            c.pre_exec(|| {
                rustix::process::setsid().map(|_| ()).map_err(std::io::Error::from)
            });
        }
        c.spawn().map(|_| ())
    }
}

/// Start the session after every check again. Returns what the card shows about the start.
pub fn launch(rec: &Value, paths: &GoPaths, run: &dyn Runner, get_env: &dyn Fn(&str) -> Option<String>) -> Result<Value, SgError> {
    // the preview starts no session, whoever calls (the routes already refuse every POST in shadow mode)
    if crate::core::state::is_shadow() {
        return err(409, "shadow mode (read only): no session is started");
    }
    let blank = super::super::agents::text::truthy(rec.get("blank"));
    validate(rec, blank)?;
    let g = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    if g("place") == "wsl" {
        let binary = newest_binary(&paths.cli_dir)?;
        // systemd-run --user finds the user's systemd through XDG_RUNTIME_DIR
        let filled = userbus::filled_vars(get_env, userbus::uid()).or_else(|e| err(500, format!("cannot start a scope: {e}")))?;
        let mut env = clean_env(get_env)?;
        env.extend(get_env("XDG_RUNTIME_DIR").filter(|x| !x.is_empty()).map(|x| ("XDG_RUNTIME_DIR".to_string(), x)));
        env.extend(filled.into_iter().map(|(k, v)| (k.to_string(), v)));
        // the session itself: the login shell's PATH, and the runtime folder `systemctl --user` and `job` need
        let mut session = clean_env(get_env)?;
        for (k, v) in &mut session {
            if k == "PATH" {
                *v = loginenv::path(v, get_env, loginenv::LIMIT);
            }
        }
        session.extend(env.iter().filter(|(k, _)| k == "XDG_RUNTIME_DIR").cloned());
        let argv = wsl_argv(rec, &binary.to_string_lossy(), &session);
        match run.run(&argv, &env, 30) {
            Ok((0, ..)) => {}
            Ok((code, out, e)) => return err(500, format!("tmux failed ({code}): {}", if e.is_empty() { out.trim() } else { e.trim() })),
            Err(e) => return err(500, format!("tmux failed: {e}")),
        }
        return Ok(json!({"binary_version": binary_version(&binary)}));
    }
    let Some(win) = &paths.win else { return err(500, "a Windows session needs the Windows Claude folder in `claude_homes` (no Windows side is configured)") };
    let fail = |e: std::io::Error, what: &Path| SgError { code: 500, msg: format!("cannot write {}: {e}", what.display()) };
    std::fs::create_dir_all(&win.temp).map_err(|e| fail(e, &win.temp))?;
    // a UTF-8 file with a byte order mark: PowerShell 5.1 reads it as UTF-8
    let bom = |t: &str| [&b"\xef\xbb\xbf"[..], t.as_bytes()].concat();
    let w = |name: &str, text: &str| -> Result<(), SgError> { std::fs::write(win.temp.join(name), bom(text)).map_err(|e| fail(e, &win.temp.join(name))) };
    let id = g("id");
    w("go.ps1", GO_PS1)?;
    w(&format!("{id}.name.txt"), &g("title"))?;
    let wp = |n: &str| format!("{}\\{n}", win.temp_win);
    // nothing typed by an agent is on this line except the folder (no cmd.exe metacharacter) and the allow-listed model and mode
    let mut argv: Vec<String> = [win.cmd.to_string_lossy().as_ref(), "/c", "start", WIN_TITLE, "powershell.exe", "-NoExit", "-ExecutionPolicy", "Bypass", "-File"].map(String::from).to_vec();
    argv.extend([wp("go.ps1"), "-NameFile".into(), wp(&format!("{id}.name.txt")), "-Model".into(), g("model"), "-Mode".into(), g("mode")]);
    if !g("prompt").is_empty() {
        w(&format!("{id}.txt"), &g("prompt"))?;
        argv.extend(["-PromptFile".into(), wp(&format!("{id}.txt"))]);
    }
    argv.extend(["-Dir".into(), g("dir")]);
    if super::super::agents::text::truthy(rec.get("auto_started")) {
        argv.push("-Auto".into());
    }
    // stdio detached: otherwise the WSL-side caller hangs until the window closes
    match run.spawn_detached(&argv, &win.cmd.parent().and_then(Path::parent).and_then(Path::parent).map(|d| d.to_path_buf()).unwrap_or_else(|| PathBuf::from("/"))) { // fallback: a command with no drive folder starts from the root
        Ok(()) => Ok(json!({})),
        Err(e) => err(500, format!("cannot start {}: {e}", win.cmd.display())),
    }
}

/// The folder name Claude gives a working directory: every character that is not a letter or digit becomes `-`.
pub fn dirkey(d: &str) -> String {
    d.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The session link of the newest transcript in `projects/dirkey` written since `since` whose first user message is `prompt`.
pub fn find_link(projects: &Path, dirkey: &str, prompt: &str, since: f64) -> Option<String> {
    let d = projects.join(dirkey);
    let rd = std::fs::read_dir(&d).ok()?; // fallback: Python does the same: no folder yet means no transcript yet
    let mut files: Vec<(f64, PathBuf)> = rd
        .flatten() // fallback: a transcript folder entry that cannot be read is left out
        .filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl"))
        .filter_map(|e| {
            let m = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64(); // fallback: Python does the same: a file that cannot be stat'ed is skipped
            (m >= since).then(|| (m, e.path()))
        })
        .collect();
    files.sort_by(|a, b| b.0.total_cmp(&a.0));
    static L: OnceLock<Regex> = OnceLock::new();
    let link_re = L.get_or_init(|| Regex::new(r"https://claude\.ai/code/session_\w+").expect("fixed pattern"));
    for (_, f) in files {
        let Ok(text) = std::fs::read(&f) else { continue }; // fallback: Python does the same: a transcript that cannot be read is skipped
        let text = String::from_utf8_lossy(&text);
        let (mut first, mut link): (Option<String>, Option<String>) = (None, None);
        for line in text.lines() {
            let Ok(o) = serde_json::from_str::<Value>(line) else { continue }; // fallback: Python does the same: a line that is not JSON is skipped
            if first.is_none() && o.get("type").and_then(Value::as_str) == Some("user") {
                let c = o.get("message").and_then(|m| m.get("content"));
                let f1 = match c {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(a)) => a.iter().filter(|b| b.is_object()).map(|b| b.get("text").and_then(Value::as_str).unwrap_or("")).collect(), // fallback: a block with no text adds nothing
                    _ => String::new(), // fallback: a content with no text parts has no text
                };
                if f1.trim() != prompt.trim() {
                    break;
                }
                first = Some(f1);
            }
            if o.get("subtype").and_then(Value::as_str) == Some("bridge_status") {
                let src = o.get("url").filter(|v| super::super::agents::text::truthy(Some(v))).or_else(|| o.get("content")).map_or_else(String::new, |v| v.as_str().map_or_else(|| v.to_string(), String::from)); // fallback: a missing url and content show as empty text
                if let Some(m) = link_re.find(&src) {
                    link = Some(m.as_str().to_string());
                }
            }
        }
        if first.is_some_and(|f| f.trim() == prompt.trim()) && link.is_some() {
            return link;
        }
    }
    None
}

/// After a start: the folder-trust question in the tmux pane (WSL, first 20 s), then the session link (60 s). Ends with the record
/// updated. `now` and `sleep` are the clock (replaced in tests).
pub fn watch(rec: &Value, store: &Store, projects: &Path, capture: &dyn Fn(&str) -> Result<String, SgError>, now: &dyn Fn() -> f64, sleep: &dyn Fn(f64)) {
    let g = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let rid = g("id");
    let t0 = rec.get("started_t").and_then(Value::as_f64).filter(|t| *t != 0.0).unwrap_or_else(now); // fallback: a record with no start time is watched from now, as Python
    let upd = |fields: &[(&str, Value)]| {
        if let Err(e) = store.update(&rid, fields) {
            eprintln!("session go {rid}: cannot record the result: {e}");
        }
    };
    if g("prompt").is_empty() {
        upd(&[("note", json!("link not looked for (blank session); check the Claude app"))]);
        return;
    }
    static T: OnceLock<Regex> = OnceLock::new();
    let trust = T.get_or_init(|| Regex::new(r"(?i)trust (this|the files in this) folder").expect("fixed pattern"));
    let key = dirkey(&g("dir"));
    let wsl = g("place") == "wsl";
    loop {
        if wsl && now() - t0 <= TRUST_S {
            match capture(&format!("go-{rid}")) {
                Ok(pane) if trust.is_match(&pane) => {
                    upd(&[("status", json!("needs_desk")), ("done_t", json!(now())), ("note", json!("trust this folder on the PC first"))]);
                    eprintln!("session go {rid}: folder-trust question left for the user");
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    upd(&[("status", json!("failed")), ("done_t", json!(now())), ("error", json!(e.msg))]);
                    eprintln!("session go {rid}: {e}");
                    return;
                }
            }
        }
        if let Some(link) = find_link(projects, &key, &g("prompt"), t0 - 5.0) {
            upd(&[("link", json!(link)), ("note", json!(""))]);
            return;
        }
        if now() - t0 >= LINK_S {
            break;
        }
        sleep(1.0);
    }
    if !wsl {
        // the window may wait for an answer that needs someone at the PC
        upd(&[("status", json!("needs_desk")), ("done_t", json!(now())), ("link", json!("")), ("note", json!("waiting for an answer in the window on the PC"))]);
    } else {
        upd(&[("link", json!("")), ("note", json!("link not found; check the Claude app"))]);
    }
    eprintln!("session go {rid}: link not found in {} after {LINK_S} s", projects.join(&key).display());
}

/// The real launcher and watcher of the dashboard: the launch runs the commands, the watcher is a thread that reads the pane and
/// the transcripts.
pub fn real_hooks(paths: std::sync::Arc<GoPaths>) -> Hooks {
    let p2 = paths.clone();
    Hooks {
        launch: Box::new(move |rec| launch(rec, &paths, &RealRunner, &|k| std::env::var(k).ok())), // fallback: a variable that is not set or not text is absent
        watch: Box::new(move |rec| {
            let (paths, rec) = (p2.clone(), rec.clone());
            let spawned = std::thread::Builder::new().name("go-watch".into()).spawn(move || {
                let store = Store { paths: &paths };
                let projects = if rec["place"] == "windows" {
                    match &paths.win {
                        Some(w) => w.projects.clone(),
                        None => {
                            eprintln!("session go {}: no Windows side is configured", rec["id"]);
                            return;
                        }
                    }
                } else {
                    paths.wsl_projects.clone()
                };
                let capture = |name: &str| -> Result<String, SgError> {
                    match Command::new("tmux").args(["capture-pane", "-p", "-t", name]).stdin(Stdio::null()).output() {
                        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
                        Ok(o) => err(500, format!("the tmux session {name} is gone: {}", String::from_utf8_lossy(&o.stderr).trim())),
                        Err(e) => err(500, format!("cannot run tmux: {e}")),
                    }
                };
                watch(&rec, &store, &projects, &capture, &crate::core::when::now, &|s| std::thread::sleep(std::time::Duration::from_secs_f64(s)));
            });
            if let Err(e) = spawned {
                eprintln!("session go: cannot start the watcher thread: {e}");
            }
        }),
    }
}
