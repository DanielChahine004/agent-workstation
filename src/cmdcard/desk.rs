//! Desk commands that are held jobs: `job run --hold --desk --does TEXT --risk TEXT -- CMD` registers any script as a command only the user
//! may start. Its card shows the command, the text of every script the command names, what it does and its risk; only the tap on that card
//! starts it (`POST /api/command/start`), and only while the command, the program it resolves to, those scripts and the saved environment
//! are what the card showed; the same is checked once more just before the command runs. What a script calls or reads in turn is not shown
//! or pinned, and the saved environment is pinned but not drawn: a desk job runs as written, which is why its card says so.

use super::{refuse, rules, CardError, NOTE_MAX};
use crate::core::record::JobRecord;
use crate::gocard::sha256;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The record key that makes a held job a desk command: `{"does": TEXT, "risk": TEXT}`.
pub const KEY: &str = "desk";
/// The longest script a desk card shows; a longer one cannot be filed.
pub const SCRIPT_MAX: u64 = 64 * 1024;
/// An ended desk job stays in the view this long.
const KEEP_S: f64 = 24.0 * 3600.0;

/// A file the command names. A text file is on the card whole; any other is named with its size and pinned by size and time of change.
#[derive(Debug, Clone, PartialEq)]
pub struct Script {
    pub path: PathBuf,
    /// None for a file that is not text the card can show.
    pub text: Option<String>,
    /// What must still hold at the start: the sha256 of the text, or size and time of change of a file that is not text.
    pub pin: String,
}

/// Characters that make a shell do more than run one program with its words. A desk command has none: what it does beyond that is in a
/// script, which the card shows.
const SHELL: &str = ";&|<>$`(){}[]*?~!#\\\"'\n\r\t";

/// The command as its plain words; refused when the shell would read anything else in it.
pub fn words(cmd: &str) -> Result<Vec<String>, CardError> {
    if let Some(c) = cmd.chars().find(|c| SHELL.contains(*c) || rules::hidden_text(&c.to_string())) {
        return refuse(400, format!("a desk command is one program and its plain words; `{}` is none: put the rest in a script, which the card shows", c.escape_default()));
    }
    let w: Vec<String> = cmd.split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect();
    if w.is_empty() {
        return refuse(400, "a desk command needs a program");
    }
    Ok(w)
}

/// The program the first word runs, as the job's saved `PATH` finds it: the card shows this file, not a name.
pub fn program(word: &str, cwd: &Path, path: &str) -> Result<PathBuf, CardError> {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0); // fallback: a file that cannot be read is not the program
    let found = if word.contains('/') { Some(cwd.join(word)).filter(|p| runs(p)) } else { path.split(':').filter(|d| d.starts_with('/')).map(|d| Path::new(d).join(word)).find(|p| runs(p)) };
    let found = found.ok_or_else(|| CardError::new(400, format!("no program `{word}` in the job's PATH")))?;
    found.canonicalize().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", found.display())))
}

/// The files among the command's words (also after the `=` of an option) and the program itself when it is a script, each as the folder
/// `cwd` resolves it. A text file over [`SCRIPT_MAX`] is refused: the card could not show it.
pub fn scripts(words: &[String], program: &Path, cwd: &Path) -> Result<Vec<Script>, CardError> {
    use std::os::unix::fs::MetadataExt;
    let mut out: Vec<Script> = vec![];
    // fallback: not a default: a word without `=` simply names nothing more
    let named = words.iter().skip(1).flat_map(|w| [Some(w.as_str()), w.split_once('=').map(|(_, v)| v)]).flatten().filter(|w| !w.is_empty()).map(|w| cwd.join(w));
    for p in std::iter::once(program.to_path_buf()).chain(named) {
        let Ok(real) = p.canonicalize() else { continue }; // fallback: a word that names no file is no script
        let meta = real.metadata().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", real.display())))?;
        if !meta.is_file() || out.iter().any(|s| s.path == real) {
            continue;
        }
        let unshown = Script { path: real.clone(), text: None, pin: format!("not text, {} bytes, changed {}.{:09}", meta.len(), meta.mtime(), meta.mtime_nsec()) };
        if meta.len() > SCRIPT_MAX {
            // a large file is shown only if it is no text: a script too long for the card cannot be filed
            let mut head = vec![0u8; 4096];
            let n = std::fs::File::open(&real).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).map_err(|e| CardError::new(400, format!("cannot read {}: {e}", real.display())))?;
            if std::str::from_utf8(&head[..n]).is_ok_and(|t| !t.contains('\0')) || std::str::from_utf8(&head[..n]).is_err_and(|e| e.valid_up_to() + 4 > n && !head[..e.valid_up_to()].contains(&0)) {
                return refuse(400, format!("{} is {} kB of text; a desk card shows a script of at most {} kB", real.display(), meta.len() / 1024, SCRIPT_MAX / 1024));
            }
            out.push(unshown);
            continue;
        }
        let bytes = std::fs::read(&real).map_err(|e| CardError::new(400, format!("cannot read {}: {e}", real.display())))?;
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => out.push(Script { path: real, pin: sha256::hex(text.as_bytes()), text: Some(text) }),
            // fallback: not a default: a file that is no text is named on the card as not shown, and pinned by size and time
            _ => {
                // a shell or Python still runs a file with one odd byte in it: such a file is never the script of a desk command
                if program != real {
                    let odd = std::fs::read(&real).map_err(|e| CardError::new(400, format!("cannot read {}: {e}", real.display())))?;
                    if odd.starts_with(b"#!") || odd.iter().filter(|b| **b == b'\n' || (0x20..0x7f).contains(*b)).count() * 10 > odd.len() * 9 {
                        return refuse(400, format!("{} is mostly text with bytes the card cannot show: a desk command names only clean text scripts and data files", real.display()));
                    }
                }
                out.push(unshown)
            }
        }
    }
    Ok(out)
}

/// The two texts of a desk command, as the record keeps them.
pub fn texts(does: &str, risk: &str) -> Result<Value, CardError> {
    for (name, t) in [("--does", does), ("--risk", risk)] {
        let n = t.trim().chars().count();
        if n == 0 || n > NOTE_MAX || rules::hidden_text(t) {
            return refuse(400, format!("{name} must be 1 to {NOTE_MAX} characters with no line break or hidden character"));
        }
    }
    Ok(json!({"does": does.trim(), "risk": risk.trim()}))
}

/// What the card of a waiting desk job shows and pins, read fresh from the record, its saved environment and the disk. Refused when the
/// command is not plain words, names a script the card cannot show, or needs the user's own hands (sudo, stopping WSL) in the command or in
/// a script: checked at filing, each time the card is drawn, at the tap and once more just before the command runs.
pub fn card(rec: &JobRecord, state: &crate::core::state::State) -> Result<Value, CardError> {
    let d = rec.get(KEY).filter(|d| d.is_object()).ok_or_else(|| CardError::new(404, format!("{} is no desk command", rec.id())))?;
    let s = |k: &str| rec.str(k).ok_or_else(|| CardError::new(500, format!("the job record has no {k}")));
    let (cmd, cwd) = (s("cmd")?, Path::new(s("cwd")?));
    if let Some(w) = rules::desk_only(cmd) {
        return refuse(400, w);
    }
    let words = words(cmd)?;
    let env_file = state.env_path(rec.id());
    let env_text = std::fs::read(&env_file).map_err(|e| CardError::new(409, format!("the job's environment file is missing or unreadable ({e})")))?;
    let env: std::collections::HashMap<String, String> = serde_json::from_slice(&env_text).map_err(|e| CardError::new(500, format!("the job's environment file cannot be read: {e}")))?;
    let program = program(&words[0], cwd, env.get("PATH").map(String::as_str).unwrap_or(""))?; // fallback: with no PATH only a program given by its path is found
    let scripts = scripts(&words, &program, cwd)?;
    for x in &scripts {
        if let Some(w) = x.text.as_deref().and_then(rules::desk_only) {
            return refuse(400, format!("{}: {w}", x.path.display()));
        }
    }
    // fallback: a job filed with neither is shown with an empty line there
    let by = rec.str("by").unwrap_or("");
    let texts = texts(d["does"].as_str().unwrap_or(""), d["risk"].as_str().unwrap_or(""))?; // fallback: a text that is missing is empty, which is refused
    let mut v = json!({"id": rec.id(), "by": by, "dir": cwd.display().to_string(), "text": cmd, "does": texts["does"], "risk": texts["risk"], "program": program.display().to_string(),
                       "env": sha256::hex(&env_text),
                       "scripts": scripts.iter().map(|x| json!({"path": x.path.display().to_string(), "text": x.text, "sha": x.pin})).collect::<Vec<_>>()});
    v["shown"] = json!(shown_hash(&v)?);
    Ok(v)
}

/// sha256 of what the card of a desk job shows, with the job's saved environment; the page sends the hash of what it drew.
pub fn shown_hash(v: &Value) -> Result<String, CardError> {
    let t = |k: &str| v[k].as_str().ok_or_else(|| CardError::new(500, format!("the desk job's card has no text in {k}")));
    let mut parts = vec![t("id")?.to_string(), t("by")?.to_string(), t("dir")?.to_string(), t("text")?.to_string(), t("does")?.to_string(), t("risk")?.to_string(), t("program")?.to_string(), t("env")?.to_string()];
    for s in v["scripts"].as_array().ok_or_else(|| CardError::new(500, "the desk job's card has no list of scripts"))? {
        parts.push(format!("{}\n{}", t_of(s, "path")?, t_of(s, "sha")?));
    }
    Ok(sha256::hex(parts.join("\0").as_bytes()))
}

fn t_of<'a>(v: &'a Value, k: &str) -> Result<&'a str, CardError> {
    v[k].as_str().ok_or_else(|| CardError::new(500, format!("a script on the desk job's card has no {k}")))
}

/// The record key, inside [`KEY`], that holds what the user's tap saw.
pub const TAPPED: &str = "tapped";

/// Just before the command of a desk job runs: it is still, with its scripts and environment, what the user's tap saw. Any start that did
/// not come from that tap, and any change since it, ends here.
pub fn at_spawn(rec: &JobRecord, state: &crate::core::state::State) -> Result<(), CardError> {
    let Some(d) = rec.get(KEY) else { return Ok(()) };
    let tapped = d[TAPPED].as_str().ok_or_else(|| CardError::new(409, "a desk command runs only after the user's tap on its card, and this start has none"))?;
    let now = card(rec, state)?;
    if now["shown"] != tapped {
        return refuse(409, "the command, a script it names or its environment changed after the user's tap: nothing ran");
    }
    Ok(())
}

/// Has a job in this state yet to end: waiting or live?
pub(crate) fn open(state: &str) -> bool {
    state == "held" || (state != "done" && crate::core::record::LIVE.contains(&state))
}

/// Is a desk job in this state in the view: waiting, live, or ended not long ago?
pub(crate) fn in_view(state: &str, ended: Option<f64>, now: f64) -> bool {
    open(state) || ended.is_some_and(|t| now - t <= KEEP_S)
}

/// What the view shows of a desk job; None for a job that is no desk command or ended long ago. A waiting job whose card cannot be made
/// (a script grew too long, now holds sudo, cannot be read) is shown with the reason and cannot be started.
pub fn view(rec: &JobRecord, state: &crate::core::state::State, now: f64) -> Result<Option<Value>, CardError> {
    let Some(d) = rec.get(KEY).filter(|d| d.is_object()) else { return Ok(None) };
    let status = match rec.state() {
        "held" => "ready",
        "done" => "done",
        _ if rec.is_live() => "running",
        _ => "failed",
    };
    if !in_view(rec.state(), rec.f64("ended"), now) {
        return Ok(None);
    }
    let s = |k: &str| rec.str(k).unwrap_or(""); // fallback: a record without the field shows it empty
    let title = [s("why"), s("name")].into_iter().find(|t| !t.is_empty()).unwrap_or(rec.id()).to_string(); // fallback: a job with neither goes by its ID
    // fallback: a desk record always holds both texts; one without shows the line empty
    let mut v = json!({"id": rec.id(), "by": s("by"), "dir": s("cwd"), "text": s("cmd"), "does": d["does"].as_str().unwrap_or(""), "risk": d["risk"].as_str().unwrap_or(""), "scripts": [], "shown": ""});
    // a job that started shows the command alone: its scripts were pinned at the tap, and nothing waits on them any more
    if status == "ready" {
        match card(rec, state) {
            Ok(c) => v = c,
            Err(e) => v["error"] = json!(e.msg),
        }
    }
    let first = if status == "ready" { String::new() } else { first_line(&state.log_path(rec.id())) };
    for (k, x) in [("kind", json!("job")), ("title", json!(title)), ("session", json!(rec.str("session"))), ("status", json!(status)), ("state", json!(rec.state())), ("created", json!(rec.submitted())),
                   ("done_t", json!(rec.f64("ended"))), ("exit", json!(rec.i64("exit"))), ("first", json!(first)), ("blocked", json!(rec.str("blocked"))), ("note", json!(rec.str("note")))] {
        v[k] = x;
    }
    Ok(Some(v))
}

/// The first line of a job's log with text in it, cut for the card.
fn first_line(log: &Path) -> String {
    use std::io::Read;
    let mut head = vec![0u8; 2000];
    // fallback: a job that wrote no log yet has no first line
    let n = std::fs::File::open(log).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    // fallback: a job with no output yet has no first line
    String::from_utf8_lossy(&head[..n]).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().filter(|c| !rules::hidden_text(&c.to_string())).take(200).collect() // fallback: no output, no line
}
