//! The delivery guard of a voice message (Python `job.py` `voice_guard_dir`, `voice_guard_settings`, `voice_guard_check` and
//! `voice_guard.py`). A voice delivery run gets one PreToolUse hook that allows exactly one SendMessage with the approved recipient
//! and text; the dashboard reports "delivered" only when the hook allowed that call. The hook is this binary's `_voice-guard DIR`
//! command, so no Python is needed; [`settings`] makes a hook that cannot run deny too. `DIR` (mode 700) holds `expected.json`
//! (mode 600), written before the run starts; the model never sees `DIR`'s path or contents. An allowed call creates
//! `DIR/allowed`; a denied call adds one line to `DIR/denied.jsonl`.

use super::nudge::Side;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Fields Claude Code itself adds to the call before the hook sees it: copies of `to` and `message` ("=name": must equal that
/// approved value) and two constants.
const MIRROR: &[(&str, &str)] = &[("recipient", "=to"), ("content", "=message"), ("type", "message"), ("recipient_kind", "name")];
const SHAPE: &str = "wrong fields: call SendMessage with exactly the fields `to` and `message` (load its schema with ToolSearch first). Got: ";

/// Seconds the hook command may run before it denies (`-k`: 5 more, then it is killed).
const COMMAND_LIMIT_S: u32 = 30;
/// Seconds Claude Code gives the hook; longer than the command's own limit, so that one speaks first.
const HOOK_LIMIT_S: u32 = 60;

fn safe_path(x: &str) -> bool {
    !x.is_empty() && x.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
}

/// The folder (mode 700) under `base` for one delivery to the titles `to`, holding `expected.json` (mode 600).
pub fn guard_dir(base: &Path, to: &[String], message: &str) -> Result<PathBuf, String> {
    DirBuilder::new().recursive(true).create(base).map_err(|e| format!("cannot create {}: {e}", base.display()))?;
    let mut b = [0u8; 8];
    crate::core::random::fill(&mut b).map_err(|e| format!("cannot read random bytes: {e}"))?;
    let d = base.join(format!("tmp{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()));
    DirBuilder::new().mode(0o700).create(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let p = d.join("expected.json");
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
    f.write_all(json!({"to": to, "message": message}).to_string().as_bytes()).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
    Ok(d)
}

/// The `--settings` JSON of a voice delivery run: one PreToolUse hook on every tool, `exe _voice-guard d`. A Windows run reaches the
/// WSL binary through wsl.exe. Err on an unsafe path or distro name.
///
/// The guard fails closed: Claude Code blocks a call on hook exit 2 only, so the command turns every failure into exit 2
/// (exit 2, saying why: no wsl.exe or binary, a crash, a signal, `timeout`'s limit). It exits 0 only when the guard's allow answer is on
/// stdout, because Git Bash turns the Windows exit codes 256, 512 and 65536 into 0. And `onFailure: block` (Claude Code 2.1.295 and
/// later) covers what the command cannot: a shell that does not start and the hook's own time limit.
pub fn settings(side: Side, exe: &Path, d: &Path, distro: Option<&str>) -> Result<String, String> {
    let (exe, d) = (exe.display().to_string(), d.display().to_string());
    for x in [&exe, &d] {
        if !safe_path(x) {
            return Err(format!("unsafe guard path {x:?}"));
        }
    }
    let bound = format!("/usr/bin/timeout -k 5 {COMMAND_LIMIT_S} "); // absolute: Windows has another timeout.exe on PATH
    let cmd = match side {
        Side::Wsl => {
            // fallback: macOS has no /usr/bin/timeout; a hang there is left to the hook's own limit, which blocks
            let bound = if cfg!(target_os = "linux") { bound.as_str() } else { "" };
            format!("{bound}{exe} _voice-guard {d}")
        }
        Side::Windows => {
            let distro = distro.filter(|s| !s.is_empty()).unwrap_or("Ubuntu"); // fallback: no distro name is Ubuntu, as Python
            if !safe_path(distro) || distro.contains('/') {
                return Err(format!("unsafe distro name {distro:?}"));
            }
            // Git Bash (the hook shell on Windows) rewrites an argument that starts with one "/" into a Windows path; "//" is left alone
            // by Git Bash, cmd and PowerShell, and Linux reads it as "/"
            format!("{bound}wsl.exe -d {distro} --exec /{exe} _voice-guard /{d}")
        }
    };
    // the guard's stdin passes into `$(..)`; its answer is printed only if it allows, anything else is exit 2
    let cmd = format!(r#"out=$({cmd}) && case $out in *'"permissionDecision":"allow"'*) printf '%s\n' "$out";; *) exit 2;; esac || {{ rc=$?; [ "$rc" = 2 ] || echo "the delivery guard could not run (exit $rc; 124 is its time limit)" >&2; exit 2; }}"#);
    let hook = json!({"type": "command", "command": cmd, "shell": "bash", "timeout": HOOK_LIMIT_S, "onFailure": "block"});
    // a settings file's `disableAllHooks: true` would switch the guard off; `--settings` overrides it
    Ok(json!({"disableAllHooks": false, "hooks": {"PreToolUse": [{"matcher": "*", "hooks": [hook]}]}}).to_string())
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn shape(inp: Option<&Value>) -> String {
    // fallback: a tool_input that is not an object has no field names to list, as Python
    let mut keys: Vec<String> = inp.and_then(Value::as_object).map(|o| o.keys().map(|k| cut(k, 30)).collect()).unwrap_or_default();
    keys.sort();
    format!("{SHAPE}{}", cut(&keys.join(", "), 120))
}

/// The file an allowed send to the title at `i` of the approved list leaves.
fn marker(d: &Path, i: usize) -> PathBuf {
    d.join(if i == 0 { "allowed".to_string() } else { format!("allowed{i}") })
}

/// Which part of a SendMessage call differs from the approved one, for the log: the recipient it tried, or where the text first
/// differs with a few characters of each side (25 Dec 2026: two tells were blocked and the log could not say why).
fn what_differs(titles: &[Value], o: &Map<String, Value>, want: &Value) -> String {
    if !titles.contains(&o["to"]) {
        return format!("recipient {} is not among {}", o["to"], Value::Array(titles.to_vec()));
    }
    let (got, want) = (o["message"].as_str().unwrap_or(""), want.as_str().unwrap_or("")); // fallback: a non-text message reads as empty here; the call is denied either way
    let (g, w): (Vec<char>, Vec<char>) = (got.chars().collect(), want.chars().collect());
    let i = g.iter().zip(&w).take_while(|(a, b)| a == b).count();
    // the kind of character on each side, never the text: a spoken message stays out of the log
    let kind = |v: &[char]| match v.get(i) {
        None => "end",
        Some(c) if c.is_whitespace() => "space",
        Some('"' | '\'' | '`' | '\\') => "quote or backslash",
        Some(c) if c.is_alphanumeric() => "letter or digit",
        Some(_) => "punctuation",
    };
    format!("text differs at character {i} of {} (sent {} long): sent {}, approved {}", w.len(), g.len(), kind(&g), kind(&w))
}

/// `(allow, reason)` for one tool call (the hook's stdin, parsed) against folder `d`. Creates `d/allowed` when it allows.
pub fn decide(d: &Path, call: &Value) -> Result<(bool, String), String> {
    let p = d.join("expected.json");
    let exp: Value = serde_json::from_str(&std::fs::read_to_string(&p).map_err(|e| format!("cannot read {}: {e}", p.display()))?).map_err(|e| format!("{}: {e}", p.display()))?;
    let name = call.get("tool_name").and_then(Value::as_str);
    if call.is_object() && name == Some("ToolSearch") {
        return Ok((true, "a schema lookup".into())); // reads tool definitions only; the run needs it to load SendMessage's schema
    }
    if name != Some("SendMessage") {
        return Ok((false, "only the approved SendMessage call may run".into()));
    }
    let inp = call.get("tool_input");
    let known = |k: &str| matches!(k, "to" | "message" | "summary") || MIRROR.iter().any(|(m, _)| *m == k);
    let Some(o) = inp.and_then(Value::as_object).filter(|o| o.keys().all(|k| known(k)) && o.contains_key("to") && o.contains_key("message")) else {
        // a wrong shape, not a changed message: nothing is sent, and the run is told the right shape so it can try again
        return Ok((false, shape(inp)));
    };
    let differs = "the recipient or the text differs from the approved message";
    let titles = exp["to"].as_array().ok_or_else(|| format!("{}: no list of titles", p.display()))?;
    let Some(at) = titles.iter().position(|t| *t == o["to"]).filter(|_| o["message"] == exp["message"]) else { return Ok((false, format!("{differs} ({})", what_differs(titles, o, &exp["message"])))) };
    for (k, want) in MIRROR {
        let Some(v) = o.get(*k) else { continue };
        let w: Value = match want.strip_prefix('=') {
            Some(f) => o[f].clone(), // both were checked above
            None => json!(want),
        };
        let preview = *k == "content"
            && v.as_str().zip(w.as_str()).is_some_and(|(v, w)| v.ends_with('\u{2026}') && v.chars().count() > 1 && w.starts_with(&v[..v.len() - '\u{2026}'.len_utf8()])); // a shortened preview
        if *v != w && !preview {
            return Ok((false, differs.into()));
        }
    }
    // `summary` is a label for the sender's own transcript row and is not transmitted (SendMessage's schema), so its words are free
    if let Some(s) = o.get("summary") {
        if !s.as_str().is_some_and(|s| s.chars().count() <= 200) {
            return Ok((false, format!("{SHAPE}summary")));
        }
    }
    // create_new: of two calls, even at once, only one creates the marker
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(marker(d, at)) {
        Ok(_) => Ok((true, "the approved message".into())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok((false, "the approved message was already sent".into())),
        Err(e) => Err(format!("cannot create the marker: {e}")),
    }
}

/// The hook (`job _voice-guard DIR`): exit 0 allows, exit 2 denies. Any error denies, because Claude Code lets a call through when a
/// hook fails with another exit code.
pub fn hook_main(d: &Path, stdin: &mut dyn Read) -> i32 {
    let run = || -> Result<i32, String> {
        let mut text = String::new();
        stdin.read_to_string(&mut text).map_err(|e| format!("cannot read the call: {e}"))?;
        let call: Value = serde_json::from_str(&text).unwrap_or(Value::Null); // fallback: a call that does not parse is the null call, which `decide` denies, as Python
        let (ok, why) = decide(d, &call)?;
        if ok {
            println!("{}", json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow", "permissionDecisionReason": why}}));
            return Ok(0);
        }
        let rec = json!({"tool": call.get("tool_name"), "why": why, "kind": if why.starts_with(SHAPE) { "shape" } else { "altered" }});
        let p = d.join("denied.jsonl");
        let mut f = OpenOptions::new().append(true).create(true).mode(0o600).open(&p).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
        writeln!(f, "{rec}").map_err(|e| format!("cannot write {}: {e}", p.display()))?;
        eprintln!("Denied: {why}");
        Ok(2)
    };
    let mut run = run;
    // fallback: an error denies the call (exit 2) after naming the cause on stderr
    run().unwrap_or_else(|e| {
        eprintln!("Denied: the guard failed ({e})");
        2
    })
}

/// What a guarded delivery carries: the failure names a voice message only when it was one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Voice,
    Message,
}

impl Origin {
    pub fn altered(self) -> &'static str {
        match self {
            Origin::Voice => "voice message altered in delivery (blocked)",
            Origin::Message => "message altered in delivery (blocked)",
        }
    }
}

/// Whether the guard allowed the one send to the title at `i` of the approved list. `false`: nothing went to it.
pub fn allowed(d: &Path, i: usize) -> bool {
    marker(d, i).exists()
}

/// After a guarded run: a title counts as sent only if the guard allowed its one call ([`marker`]). A denied call of another tool,
/// or of SendMessage with another recipient or text, marks every title with no allowed call failed ([`Origin::altered`]); a title whose call was allowed got exactly the approved text, also when the run had a denied try first. A SendMessage
/// call with the wrong fields (kind "shape": the run guessed the schema) does not, because nothing was sent and the run may try
/// again. Each denial is printed to stderr (tool and reason, never the text). Returns `(results, altered)`.
pub fn check(d: &Path, titles: &[String], origin: Origin, res: HashMap<String, Option<String>>) -> Result<(HashMap<String, Option<String>>, bool), String> {
    let mut altered = false;
    match std::fs::read_to_string(d.join("denied.jsonl")) {
        Ok(t) => {
            for line in t.lines() {
                let rec: Value = serde_json::from_str(line).unwrap_or(Value::Null); // fallback: a bad line reads as {}, as Python
                // fallback: a missing field prints as None, as Python
                let s = |k: &str| match rec.get(k) {
                    Some(Value::String(x)) => x.clone(),
                    Some(v) => v.to_string(),
                    None => "None".to_string(),
                };
                eprintln!("voice guard denied: {}: {}", cut(&s("tool"), 40), cut(&s("why"), 400));
                if rec.get("kind").and_then(Value::as_str) != Some("shape") {
                    altered = true;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // no denied call: no file
        Err(e) => return Err(format!("cannot read {}: {e}", d.join("denied.jsonl").display())),
    }
    let mut out = HashMap::new();
    for (i, t) in titles.iter().enumerate() {
        let allowed = allowed(d, i);
        let r: Option<String> = res.get(t).and_then(|v| v.clone());
        let v = if allowed {
            r
        } else if altered {
            Some(origin.altered().to_string())
        } else {
            r.or_else(|| Some("the delivery guard saw no approved send".to_string()))
        };
        out.insert(t.clone(), v);
    }
    Ok((out, altered))
}
