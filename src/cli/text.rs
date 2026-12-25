//! Text helpers ported from Python: `shlex`, job names (job.py:13130), plain-words check of `--why` (job.py:13226) and the
//! failure classifier (job.py:3562-3767).

use regex::Regex;
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

/// Python's `shlex.split(s)` (POSIX mode, no comments). Err names the cause.
pub fn shlex_split(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match it.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match it.next() {
                        Some('"') => break,
                        Some('\\') => match it.peek() {
                            Some(&n) if n == '"' || n == '\\' => {
                                cur.push(n);
                                it.next();
                            }
                            Some(_) => cur.push('\\'),
                            None => return Err("No closing quotation".into()),
                        },
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '\\' => {
                have = true;
                match it.next() {
                    Some(x) => cur.push(x),
                    None => return Err("No escaped character".into()),
                }
            }
            x => {
                have = true;
                cur.push(x);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// Python's `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn shlex_join(words: &[String]) -> String {
    words.iter().map(|w| shlex_quote(w)).collect::<Vec<_>>().join(" ")
}

/// Last path component, as `Path(s).name`.
pub fn path_name(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    // fallback: a split always yields a first piece; the default is never used
    t.rsplit('/').next().unwrap_or("")
}

const SETUP: [&str; 14] = ["cd", "export", "source", ".", "set", "mkdir", "echo", "ulimit", "umask", "unset", "trap", "true", ":", "set"];
const WRAPPERS: [&str; 11] = ["env", "nice", "ionice", "nohup", "time", "stdbuf", "exec", "command", "taskset", "chrt", "setsid"];
const ARG_FLAGS: [&str; 15] = ["-n", "-c", "-u", "-e", "--environment", "--manifest-path", "-p", "--project", "--name", "-C", "-k", "--signal", "-i", "-o", "-n"];

/// What a view shows of an `--on` job: the words given after `--`, the ssh script the tool made of them, and a name to put
/// in place of a stored one that was made of pixi options.
pub struct OnView {
    pub command: String,
    pub script: String,
    pub name: Option<String>,
}

/// None for a job that did not run with `--on`.
pub fn on_view(rec: &crate::core::record::JobRecord) -> Option<OnView> {
    let on = rec.str("on").filter(|o| !o.is_empty())?;
    let words = rec.str("run_cmd");
    // a record written before the words were stored cannot show them: it says where the script is
    // fallback: an old record has no `run_cmd`; the line says so and names where the script is
    let command = words.map_or_else(|| format!("ran on {on} (generated script in the log)"), String::from);
    // a name the tool made of leading pixi options (`-e engine`) is made again from the words
    let name = words.filter(|_| rec.str("name").is_some_and(|n| n.starts_with('-'))).map(job_name);
    // fallback: a record with no command has no script to show
    Some(OnView { command, script: rec.str("cmd").unwrap_or("").to_string(), name })
}

/// Give an `--on` record, for a view only, the command and name of [`on_view`] in place of the script's; returns the script.
pub fn show_on(j: &mut crate::core::record::JobRecord) -> Option<String> {
    let v = on_view(j)?;
    j.set("cmd", v.command);
    if let Some(name) = v.name {
        j.set("name", name);
    }
    Some(v.script)
}

/// How many words at the start of `t` are options of `pixi run`, which an `--on` command may begin with.
fn pixi_options(t: &[String]) -> usize {
    let mut i = 0;
    while let Some(w) = t.get(i) {
        i += match w.as_str() {
            "-e" | "--environment" | "--manifest-path" => 2,
            "--frozen" | "--no-install" | "--clean-env" => 1,
            _ if w.starts_with("--environment=") || w.starts_with("--manifest-path=") => 1,
            _ => break,
        };
    }
    i.min(t.len())
}

/// `NAME=value`, whatever the value holds.
fn assignment(w: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^[A-Za-z_]\w*=").is_match(w)
}

/// Name of the first real step of a compound command (`cd x && python fit.py` -> `fit.py`), as Python's `job_name`.
pub fn job_name(cmd: &str) -> String {
    // Python: an unbalanced quote leaves `t` empty and the name comes from the split on `;` / `&&` / `||`.
    // fallback: Python does the same: a command shlex cannot split is split another way
    let t = shlex_split(cmd).unwrap_or_default();
    // leading pixi options are passed over only when a program follows them; else the name is made as before
    let k = pixi_options(&t);
    if k > 0 && t[k..].iter().any(|w| w != "env" && !assignment(w)) {
        return job_name(&shlex_join(&t[k..]));
    }
    if t.len() >= 3 && ["bash", "sh", "zsh"].contains(&path_name(&t[0])) && ["-c", "-lc", "-ec"].contains(&t[1].as_str()) {
        return job_name(&t[2]);
    }
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    static ASSIGN: OnceLock<Regex> = OnceLock::new();
    let parts: Vec<&str> = re(&SPLIT, r"\s*(?:;|&&|\|\|)\s*").split(cmd).filter(|x| !x.trim().is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        // fallback: a split always yields a first piece; the default is never used
        let first = part.split_whitespace().next().unwrap_or("");
        let assign = re(&ASSIGN, r"^\w+=\S*$").is_match(first);
        if (!SETUP.contains(&first) && !assign) || i == parts.len() - 1 {
            return step_name(part);
        }
    }
    step_name(cmd)
}

/// A following subcommand word (`eval`, `timing`), if there is one.
fn sub(t: &[String], i: usize) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    match t.get(i) {
        Some(w) if re(&R, r"^[a-z][a-z0-9_-]{1,23}$").is_match(w) => format!(" {w}"),
        _ => String::new(), // fallback: a word that does not look like a command name is left out
    }
}

fn step_name(cmd: &str) -> String {
    // fallback: Python does the same: a command shlex cannot split is split another way
    let t: Vec<String> = shlex_split(cmd).unwrap_or_else(|_| cmd.split_whitespace().map(String::from).collect());
    let n = t.len();
    let mut i = 0;
    let skip_opts = |mut i: usize, takes: &[&str]| {
        while i < n && t[i].starts_with('-') {
            i += if takes.contains(&t[i].as_str()) && !t[i].contains('=') { 2 } else { 1 };
        }
        i
    };
    static PY: OnceLock<Regex> = OnceLock::new();
    for _ in 0..12 {
        if i >= n {
            break;
        }
        let w = path_name(&t[i]);
        if assignment(&t[i]) || (t[i].contains('=') && !t[i].starts_with('-') && w == t[i]) {
            i += 1;
        } else if WRAPPERS.contains(&w) {
            i = skip_opts(i + 1, &ARG_FLAGS);
        } else if w == "timeout" {
            i = skip_opts(i + 1, &ARG_FLAGS) + 1;
        } else if ["pixi", "uv", "conda", "mamba", "micromamba", "poetry"].contains(&w) && i + 1 < n && t[i + 1] == "run" {
            i = skip_opts(i + 2, &ARG_FLAGS);
        } else if re(&PY, r"^python[\d.]*$").is_match(w) {
            let mut j = i + 1;
            while j < n && t[j].starts_with('-') && t[j] != "-m" && t[j] != "-c" {
                j += 1;
            }
            if j < n && t[j] == "-m" && j + 1 < n {
                // fallback: a split always yields a first piece; the default is never used
                let m = t[j + 1].rsplit('.').next().unwrap_or("");
                return format!("{m}{}", sub(&t, j + 2));
            }
            if j < n && t[j] == "-c" {
                return "python -c".into();
            }
            i = j;
        } else if ["bash", "sh", "zsh"].contains(&w) {
            let j = skip_opts(i + 1, &[]);
            if i + 1 < n && t[i + 1] == "-c" && i + 2 < n {
                return job_name(&t[i + 2]);
            }
            i = j;
        } else {
            break;
        }
    }
    if i >= n {
        return if t.is_empty() { "job".into() } else { path_name(&t[0]).to_string() };
    }
    format!("{}{}", path_name(&t[i]), sub(&t, i + 1))
}

/// Snippets of text that are not plain words (file names, paths, hashes, job IDs, stage codes, inline code); at most 5.
/// Python's `plain_problems`.
pub fn plain_problems(text: &str) -> Vec<String> {
    static FILE: OnceLock<Regex> = OnceLock::new();
    static HASH: OnceLock<Regex> = OnceLock::new();
    static JOB: OnceLock<Regex> = OnceLock::new();
    static STAGE: OnceLock<Regex> = OnceLock::new();
    static CODE: OnceLock<Regex> = OnceLock::new();
    static PATHY: OnceLock<Regex> = OnceLock::new();
    static CODES: OnceLock<Regex> = OnceLock::new();
    let mut found: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !found.iter().any(|f| f == s) {
            found.push(s.to_string());
        }
    };
    for m in re(&CODE, r"`[^`]+`").find_iter(text) {
        add(m.as_str());
    }
    let file = re(&FILE, r"(?i)\b[\w.-]+\.(?:py|md|sh|json|csv|tex|png|svg|pdf|toml|ya?ml|txt|js|html|h5|npz|npy|root|log|ipynb|mac|cc|hh|cpp|h)\b");
    for m in file.find_iter(text) {
        add(m.as_str());
    }
    for tok in text.split_whitespace() {
        let t = tok.trim_matches(|c| "()[]{}.,;:!?\"'".contains(c));
        if !t.to_lowercase().starts_with("http") && (t.contains("~/") || re(&PATHY, r"\w[/\\]\w+[/\\]\w").is_match(t)) {
            add(t);
        }
    }
    // `\b(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}\b`: a whole hex word of 7-40 characters with a digit and a letter
    for m in re(&HASH, r"\b[0-9a-f]{7,40}\b").find_iter(text) {
        let w = m.as_str();
        if w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| (b'a'..=b'f').contains(&b)) {
            add(w);
        }
    }
    for m in re(&JOB, r"\b\d{4}-\d{6}-[0-9a-f]{4}\b").find_iter(text) {
        add(m.as_str());
    }
    for m in re(&STAGE, r"(?i)\b(?:stage|amendment)\s*\d+[a-z]?\b").find_iter(text) {
        add(m.as_str());
    }
    for m in re(&CODES, r"\b[A-Z]\d[A-Z]\b").find_iter(text) {
        add(m.as_str());
    }
    found.truncate(5);
    found
}

// ---------------------------------------------------------------- failure classifier

/// Lower-case program name without `.exe`.
fn base(tok: &str) -> String {
    // fallback: a split always yields a first piece; the default is never used
    let b = tok.replace('\\', "/").rsplit('/').next().unwrap_or("").to_lowercase();
    // fallback: a name without .exe keeps itself
    b.strip_suffix(".exe").map(String::from).unwrap_or(b)
}

fn tokens(s: &str) -> Vec<String> {
    // Python: an unbalanced quote falls back to splitting on whitespace with the quote characters blanked.
    // fallback: Python does the same: a command shlex cannot split is split another way
    shlex_split(s).unwrap_or_else(|_| s.replace(['\'', '"'], " ").split_whitespace().map(String::from).collect())
}

/// Statements of a shell command: split on `;` `&&` `||` `|` and newlines outside quotes; heredoc bodies are dropped.
fn split_stmts(cmd: &str) -> Vec<String> {
    static HEREDOC: OnceLock<Regex> = OnceLock::new();
    let c: Vec<char> = cmd.chars().collect();
    let n = c.len();
    let (mut out, mut cur): (Vec<String>, String) = (vec![], String::new());
    let (mut q, mut i, mut doc): (Option<char>, usize, Option<String>) = (None, 0, None);
    let starts = |i: usize, p: &str| c[i..].iter().take(p.chars().count()).collect::<String>() == p;
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let s = cur.trim().to_string();
        cur.clear();
        if !s.is_empty() {
            out.push(s);
        }
    };
    while i < n {
        let ch = c[i];
        if let Some(qc) = q {
            cur.push(ch);
            if ch == '\\' && qc == '"' && i + 1 < n {
                cur.push(c[i + 1]);
                i += 1;
            } else if ch == qc {
                q = None;
            }
        } else if ch == '\'' || ch == '"' {
            q = Some(ch);
            cur.push(ch);
        } else if ch == '\\' && c.get(i + 1) == Some(&'\n') {
            i += 1;
        } else if ch == '<' && starts(i, "<<") && !starts(i, "<<<") {
            let rest: String = c[i..].iter().collect();
            if let Some(m) = HEREDOC.get_or_init(|| Regex::new(r#"^<<-?\s*(['"]?)([A-Za-z_]\w*)(['"]?)"#).expect("fixed")).captures(&rest) {
                // the quote before and after the word must match, as Python's `\1`
                if m[1] == m[3] {
                    doc = Some(m[2].to_string());
                    cur.push(' ');
                    i += rest[..m.get(0).expect("whole match").end()].chars().count();
                    continue;
                }
            }
            cur.push(ch);
        } else if ch == '\n' || ch == ';' || ch == '|' || starts(i, "&&") {
            if ch == '\n' {
                if let Some(d) = doc.take() {
                    let rest: String = c[i + 1..].iter().collect();
                    let pat = format!(r"(?m)^[ \t]*{}[ \t]*$", regex::escape(&d));
                    match Regex::new(&pat).expect("escaped").find(&rest) {
                        Some(m) => i = i + 1 + rest[..m.end()].chars().count(),
                        None => i = n,
                    }
                }
            }
            flush(&mut cur, &mut out);
            if (ch == '|' && c.get(i + 1) == Some(&'|')) || ch == '&' {
                i += 1;
            }
        } else {
            cur.push(ch);
        }
        i += 1;
    }
    flush(&mut cur, &mut out);
    out
}

const OPT_VAL: [&str; 8] = ["-n", "-c", "-u", "-g", "-p", "-C", "-e", "-o"];
const OPT_VAL2: [&str; 4] = ["-i", "--manifest-path", "--environment", "--project"];
const LAUNCH: [&str; 13] = ["nice", "ionice", "nohup", "setsid", "stdbuf", "time", "sudo", "command", "exec", "env", "taskset", "chrt", "xvfb-run"];
const RUNNERS: [&str; 6] = ["pixi", "uv", "conda", "mamba", "micromamba", "poetry"];

fn takes_value(tok: &str) -> bool {
    (OPT_VAL.contains(&tok) || OPT_VAL2.contains(&tok) || tok == "--name") && !tok.contains('=')
}

/// Drop launchers from the front of a tokenised command. Returns (tokens, inner `bash -c` string).
fn strip_wrappers(mut t: Vec<String>) -> (Vec<String>, Option<String>) {
    static ASSIGN: OnceLock<Regex> = OnceLock::new();
    static CFLAG: OnceLock<Regex> = OnceLock::new();
    for _ in 0..16 {
        if t.is_empty() {
            break;
        }
        let b = base(&t[0]);
        if re(&ASSIGN, r"^[A-Za-z_]\w*=").is_match(&t[0]) || t[0] == "&" || t[0] == "!" || ["until", "while", "if", "then", "do", "else", "elif"].contains(&b.as_str()) {
            t.remove(0);
        } else if b == "timeout" {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                i += if ["-s", "-k", "--signal", "--kill-after"].contains(&t[i].as_str()) { 2 } else { 1 };
            }
            t = t.split_off((i + 1).min(t.len()));
        } else if b == "wsl" {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                if t[i] == "--" {
                    i += 1;
                    break;
                }
                i += if ["-d", "--distribution", "-u", "--user", "--cd"].contains(&t[i].as_str()) { 2 } else { 1 };
            }
            t = t.split_off(i.min(t.len()));
        } else if ["bash", "sh", "zsh", "dash"].contains(&b.as_str()) {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                if re(&CFLAG, r"^-[a-z]*c[a-z]*$").is_match(&t[i]) && i + 1 < t.len() {
                    return (vec![], Some(t[i + 1].clone()));
                }
                i += 1;
            }
            t = t.split_off(i.min(t.len()));
        } else if LAUNCH.contains(&b.as_str()) {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                i += if takes_value(&t[i]) { 2 } else { 1 };
            }
            t = t.split_off(i.min(t.len()));
        } else if RUNNERS.contains(&b.as_str()) && t.len() > 1 && t[1] == "run" {
            let mut i = 2;
            while i < t.len() && t[i].starts_with('-') {
                i += if takes_value(&t[i]) { 2 } else { 1 };
            }
            t = t.split_off(i.min(t.len()));
        } else {
            break;
        }
    }
    (t, None)
}

fn tail2(tok: &str) -> String {
    let p: Vec<&str> = tok.split(['/', '\\']).collect();
    p[p.len().saturating_sub(2)..].join("/")
}

/// The name of the command's program, after launchers, when it is one of the named checks, else None.
fn check_name(cmd: &str, depth: u32) -> Option<String> {
    static PY: OnceLock<Regex> = OnceLock::new();
    let (t, inner) = strip_wrappers(tokens(cmd));
    if let Some(inner) = inner {
        let st = split_stmts(&inner);
        return if depth < 3 && st.len() == 1 { check_name(&st[0], depth + 1) } else { None };
    }
    if t.is_empty() {
        return None;
    }
    let b = base(&t[0]);
    if ["pytest", "ctest", "prepr.sh"].contains(&b.as_str()) || tail2(&t[0]) == "tools/run_tests.py" {
        return Some(b);
    }
    if b == "git" {
        let mut i = 1;
        while i < t.len() && t[i].starts_with('-') {
            i += if ["-C", "-c", "--git-dir", "--work-tree"].contains(&t[i].as_str()) { 2 } else { 1 };
        }
        return (i < t.len() && t[i] == "commit").then(|| "git commit".to_string());
    }
    if re(&PY, r"^python[\d.]*$").is_match(&b) {
        let mut i = 1;
        while i < t.len() && t[i].starts_with('-') && t[i] != "-m" {
            i += if t[i] == "-W" || t[i] == "-X" { 2 } else { 1 };
        }
        if i + 1 < t.len() && t[i] == "-m" {
            return ["pytest", "unittest"].contains(&t[i + 1].as_str()).then(|| t[i + 1].clone());
        }
        return (i < t.len() && tail2(&t[i]) == "tools/run_tests.py").then(|| "run_tests.py".to_string());
    }
    None
}

pub const OOM_NOTE: &str = "killed: out of memory";

/// `"broke"` or `"check"` for a failed or lost job record; None for any other state. Python's `fail_kind`.
pub fn fail_kind(state: &str, note: Option<&str>, exit: Option<&serde_json::Value>, cmd: Option<&str>, check: bool) -> Option<&'static str> {
    if state != "failed" && state != "lost" {
        return None;
    }
    if state == "lost" {
        return Some("broke");
    }
    if note.is_some_and(|n| n.starts_with(OOM_NOTE) || n.starts_with("out of memory")) {
        return Some("broke");
    }
    let Some(ex) = exit.and_then(|v| v.as_i64()).filter(|_| exit.is_some_and(|v| v.is_i64() || v.is_u64())) else {
        return Some("broke");
    };
    if ex < 0 || ex == 124 || ex == 137 || ex == 126 || ex == 127 || ex > 128 {
        return Some("broke");
    }
    // fallback: no command means an empty name
    let name = check_name(cmd.unwrap_or(""), 0);
    if [2, 3, 4].contains(&ex) && name.as_deref() == Some("pytest") {
        return Some("broke");
    }
    if ex > 0 && check {
        return Some("check");
    }
    if ex > 0 && name.is_some() {
        return Some("check");
    }
    Some("broke")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    // Expected values below come from running job.py's shlex.split / shlex.join / job_name / plain_problems / fail_kind.
    #[test]
    fn name_skips_pixi_options_env_and_assignments() {
        // Expected names are the program each command runs, read off the command (spec plan/specs/oncmd.md).
        assert_eq!(job_name("-e engine env 'PYTHONPATH=$JOB_CODE/code' python '$JOB_CODE/tools/cluster_check.py' --out '$JOB_CODE/results/a.json'"), "cluster_check.py");
        assert_eq!(job_name("--environment=engine --manifest-path p/pixi.toml --frozen --no-install --clean-env python -m a.train"), "train");
        assert_eq!(job_name("-e engine bash -c 'cd x && python fit.py'"), "fit.py");
        assert_eq!(job_name("env PYTHONPATH=a/b prog"), "prog");
        assert_eq!(job_name("env A=1 B=2 prog"), "prog");
        assert_eq!(job_name("python fit.py"), "fit.py");
    }

    #[test]
    fn name_of_only_skipped_words_is_unchanged() {
        assert_eq!(job_name("-e engine"), "-e engine");
        assert_eq!(job_name("-e engine env"), "-e engine");
        assert_eq!(job_name("env A=1"), "env");
    }

    fn on_record(extra: serde_json::Value) -> crate::core::record::JobRecord {
        let mut v = json!({"id": "a", "state": "running", "on": "node1", "name": "-e engine", "cmd": "ssh node1 'generated'"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        crate::core::record::JobRecord::from_value(v).unwrap()
    }

    #[test]
    fn on_view_shows_the_given_words() {
        let v = on_view(&on_record(json!({"run_cmd": "-e engine python tools/check.py"}))).expect("an --on record");
        assert_eq!((v.command.as_str(), v.script.as_str(), v.name.as_deref()), ("-e engine python tools/check.py", "ssh node1 'generated'", Some("check.py")));
        // a name the user chose stays
        assert_eq!(on_view(&on_record(json!({"run_cmd": "python a.py", "name": "scan"}))).unwrap().name, None);
    }

    #[test]
    fn on_view_of_a_record_without_the_words() {
        let v = on_view(&on_record(json!({}))).expect("an --on record");
        assert_eq!((v.command.as_str(), v.script.as_str(), v.name), ("ran on node1 (generated script in the log)", "ssh node1 'generated'", None));
        let local = crate::core::record::JobRecord::from_value(json!({"id": "a", "state": "done", "cmd": "true"})).unwrap();
        assert!(on_view(&local).is_none());
    }

    #[test]
    fn shlex_as_python() {
        assert_eq!(shlex_split("a 'b c' \"d \\\" e\" f\\ g").unwrap(), v(&["a", "b c", "d \" e", "f g"]));
        assert_eq!(shlex_split("x ''").unwrap(), v(&["x", ""]));
        assert_eq!(shlex_split("a\\b").unwrap(), v(&["ab"]));
        assert_eq!(shlex_split("\"a\\nb\"").unwrap(), v(&["a\\nb"]));
        assert!(shlex_split("a 'b").is_err());
        assert!(shlex_split("a\\").is_err());
        assert_eq!(shlex_join(&v(&["echo", "hello compat"])), "echo 'hello compat'");
        assert_eq!(shlex_join(&v(&["sh", "-c", "echo bad >&2; exit 3"])), "sh -c 'echo bad >&2; exit 3'");
        assert_eq!(shlex_join(&v(&["a'b", ""])), "'a'\"'\"'b' ''");
    }

    #[test]
    fn names_as_python() {
        assert_eq!(job_name("echo 'hello compat'"), "echo");
        assert_eq!(job_name("sh -c 'echo bad >&2; exit 3'"), "exit");
        assert_eq!(job_name("echo held"), "echo held");
        assert_eq!(job_name("sleep 60"), "sleep");
        assert_eq!(job_name("env X=1 pixi run -e engine python -m validation.score_heldout --x"), "score_heldout");
        assert_eq!(job_name("pixi run python sobp_g4.py eval a"), "sobp_g4.py eval");
        assert_eq!(job_name("bash g4app/run_sealed2.sh"), "run_sealed2.sh");
        assert_eq!(job_name("cd x && python fit.py"), "fit.py");
        assert_eq!(job_name("python -c 'print(1)'"), "python -c");
    }

    #[test]
    fn plain_words() {
        assert!(plain_problems("compat capture").is_empty());
        assert_eq!(plain_problems("run score.py now"), v(&["score.py"]));
        assert_eq!(plain_problems("job 1217-103713-0c8d failed"), v(&["1217-103713-0c8d"]));
        assert_eq!(plain_problems("see `x` and a1b2c3d4"), v(&["`x`", "a1b2c3d4"]));
        assert_eq!(plain_problems("stage 2b"), v(&["stage 2b"]));
        assert_eq!(plain_problems("deadbeef"), Vec::<String>::new()); // no digit: not a hash
        assert_eq!(plain_problems("in ~/Code/x"), v(&["~/Code/x"]));
    }

    #[test]
    fn failure_kinds() {
        let k = |state, note, ex: serde_json::Value, cmd, check| fail_kind(state, note, Some(&ex), cmd, check);
        assert_eq!(k("done", None, json!(0), None, false), None);
        assert_eq!(k("lost", None, json!(null), None, false), Some("broke"));
        assert_eq!(k("failed", None, json!(3), Some("sh -c 'exit 3'"), true), Some("check"));
        assert_eq!(k("failed", None, json!(3), Some("sh -c 'exit 3'"), false), Some("broke"));
        assert_eq!(k("failed", None, json!(1), Some("pytest -x"), false), Some("check"));
        assert_eq!(k("failed", None, json!(2), Some("python -m pytest"), false), Some("broke"));
        assert_eq!(k("failed", None, json!(1), Some("git commit -m x"), false), Some("check"));
        assert_eq!(k("failed", None, json!(137), None, true), Some("broke"));
        assert_eq!(k("failed", Some("killed: out of memory: x"), json!(1), None, true), Some("broke"));
        assert_eq!(k("failed", None, json!(-15), None, true), Some("broke"));
        assert_eq!(k("failed", None, json!(null), None, true), Some("broke"));
        assert_eq!(k("failed", None, json!(1), Some("timeout 5 bash -c 'ctest -R a'"), false), Some("check"));
    }
}
