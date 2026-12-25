//! Desk commands that are held jobs: `job run --hold --desk --does TEXT --risk TEXT -- CMD` registers any script as a command only the user
//! may start. Its card shows the command, the text of every script the command names, what it does and its risk; only the tap on that card
//! starts it (`POST /api/command/start`), and only while the command and those scripts are what the card showed. What a script calls in turn
//! is not shown or pinned: a desk job runs as written, which is why its card says so.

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

/// A script the command names: its text is on the card.
#[derive(Debug, Clone, PartialEq)]
pub struct Script {
    pub path: PathBuf,
    pub text: String,
}

/// The text files among the command's words, each as the folder `cwd` resolves it. A word that names no file, or a program that is not
/// text, is none. A text file over [`SCRIPT_MAX`] is refused: the card could not show it.
pub fn scripts(cmd: &str, cwd: &Path) -> Result<Vec<Script>, CardError> {
    let words = crate::cli::text::shlex_split(cmd).map_err(|e| CardError::new(400, format!("the command cannot be read as words: {e}")))?;
    let mut out: Vec<Script> = vec![];
    for w in words.iter().filter(|w| !w.is_empty() && !w.starts_with('-')) {
        let p = cwd.join(w);
        let Ok(real) = p.canonicalize() else { continue }; // fallback: a word that names no file is no script
        if !real.is_file() || out.iter().any(|s| s.path == real) {
            continue;
        }
        let bytes = std::fs::read(&real).map_err(|e| CardError::new(400, format!("cannot read {}: {e}", real.display())))?;
        let Ok(text) = String::from_utf8(bytes) else { continue }; // fallback: a program that is not text is not shown
        if text.contains('\0') {
            continue;
        }
        if text.len() as u64 > SCRIPT_MAX {
            return refuse(400, format!("{} is {} kB; a desk card shows a script of at most {} kB", real.display(), text.len() / 1024, SCRIPT_MAX / 1024));
        }
        out.push(Script { path: real, text });
    }
    Ok(out)
}

/// The checks at filing: the two texts, and that neither the command nor a script it names needs the user's own hands (sudo, stopping WSL).
pub fn check(does: &str, risk: &str, cmd: &str, cwd: &Path) -> Result<Value, CardError> {
    for (name, t) in [("--does", does), ("--risk", risk)] {
        let n = t.trim().chars().count();
        if n == 0 || n > NOTE_MAX || rules::hidden_text(t) {
            return refuse(400, format!("{name} must be 1 to {NOTE_MAX} characters with no line break or hidden character"));
        }
    }
    if let Some(w) = rules::desk_only(cmd) {
        return refuse(400, w);
    }
    for s in scripts(cmd, cwd)? {
        if let Some(w) = rules::desk_only(&s.text) {
            return refuse(400, format!("{}: {w}", s.path.display()));
        }
    }
    Ok(json!({"does": does.trim(), "risk": risk.trim()}))
}

/// sha256 of what the card of a desk job shows; the page sends the hash of what it drew.
pub fn shown_hash(v: &Value) -> Result<String, CardError> {
    let t = |k: &str| v[k].as_str().ok_or_else(|| CardError::new(500, format!("the desk job's card has no text in {k}")));
    let mut parts = vec![t("id")?.to_string(), t("by")?.to_string(), t("dir")?.to_string(), t("text")?.to_string(), t("does")?.to_string(), t("risk")?.to_string()];
    for s in v["scripts"].as_array().ok_or_else(|| CardError::new(500, "the desk job's card has no list of scripts"))? {
        parts.push(format!("{}\n{}", s["path"].as_str().unwrap_or(""), s["sha"].as_str().unwrap_or(""))); // fallback: the view below always writes both
    }
    Ok(sha256::hex(parts.join("\0").as_bytes()))
}

/// What the card of a desk job shows, read fresh from its record and the disk; None for a job that is no desk command or ended long ago.
pub fn view(rec: &JobRecord, log: &Path, now: f64) -> Result<Option<Value>, CardError> {
    let Some(d) = rec.get(KEY).filter(|d| d.is_object()) else { return Ok(None) };
    let status = match rec.state() {
        "held" => "ready",
        "done" => "done",
        _ if rec.is_live() => "running",
        _ => "failed",
    };
    if matches!(status, "done" | "failed") && rec.f64("ended").is_none_or(|t| now - t > KEEP_S) {
        return Ok(None);
    }
    let s = |k: &str| rec.str(k).unwrap_or(""); // fallback: a record without the field shows it empty
    let (cmd, cwd) = (s("cmd"), s("cwd"));
    // a job that started shows the command alone: its scripts may have changed since, and nothing waits on them any more
    let scripts: Vec<Value> = if status == "ready" {
        scripts(cmd, Path::new(cwd))?.iter().map(|x| json!({"path": x.path.display().to_string(), "text": x.text, "sha": sha256::hex(x.text.as_bytes())})).collect()
    } else {
        vec![]
    };
    let first = if status == "ready" { String::new() } else { first_line(log) };
    let title = [s("why"), s("name")].into_iter().find(|t| !t.is_empty()).unwrap_or(rec.id()).to_string(); // fallback: a job with neither goes by its ID
    // fallback: a desk record always holds both texts; an empty one then fails the shown check
    let mut v = json!({"id": rec.id(), "kind": "job", "title": title, "by": s("by"), "session": rec.str("session"), "dir": cwd, "text": cmd, "does": d["does"].as_str().unwrap_or(""), "risk": d["risk"].as_str().unwrap_or(""),
                       "scripts": scripts, "status": status, "state": rec.state(), "created": rec.submitted(), "done_t": rec.f64("ended"), "exit": rec.i64("exit"), "first": first, "blocked": rec.str("blocked")});
    v["shown"] = json!(shown_hash(&v)?);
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
