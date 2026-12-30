//! Text helpers ported from Python: `shlex`, job names (job.py:13130), plain-words check of `--why` (job.py:13226) and the
//! failure classifier (job.py:3562-3767).

use crate::core::exit_cause::{classify, Facts};
use crate::core::record::JobState;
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

/// Words that open a loop, condition or group: the command follows them.
const OPENERS: [&str; 8] = ["do", "then", "else", "elif", "if", "while", "until", "{"];
/// Commands that are never what a job is for, besides [`SETUP`]; `for`, `case` and `select` head a list of words, not a program.
const NEVER: [&str; 24] = ["for", "case", "select", "done", "fi", "esac", "}", "printf", "eval", "wait", "sleep", "false", "[", "[[", "test", "local", "declare", "readonly", "read", "shopt", "exit", "return", "break", "continue"];

/// One command of a shell line: the byte ranges of its words, and whether a `(` opened a group before it.
struct Cmd {
    words: Vec<(usize, usize)>,
    grouped: bool,
}

/// The commands of a shell line in order, split at `;`, newlines, `&&`, `||`, `|`, `&` and parentheses that stand outside
/// quotes and `$(...)`; comments are left out. None for a line with an unclosed quote.
fn commands(line: &str) -> Option<Vec<Cmd>> {
    let b = line.as_bytes();
    let mut out: Vec<Cmd> = Vec::new();
    let mut cmd = Cmd { words: Vec::new(), grouped: false };
    let (mut start, mut quote, mut depth, mut i) = (None, None, 0usize, 0);
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' && q != b'\'' {
                i += 1;
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        let prev = i.checked_sub(1).map(|j| b[j]);
        let next = b.get(i + 1).copied();
        let redirect = c == b'&' && (matches!(prev, Some(b'>' | b'<')) || next == Some(b'>'));
        // `$(`, `<(` and `((` stay inside their word, as does all they hold
        let opens = c == b'(' && (depth > 0 || matches!(prev, Some(b'$' | b'<' | b'>')) || next == Some(b'('));
        let splits = depth == 0 && !opens && !redirect && matches!(c, b';' | b'\n' | b'|' | b'&' | b'(' | b')');
        if splits || (depth == 0 && matches!(c, b' ' | b'\t' | b'\r')) {
            if let Some(s) = start.take() {
                cmd.words.push((s, i));
            }
            if splits {
                // `name()` defines a function: the name runs nothing
                if c == b'(' && next == Some(b')') {
                    cmd.words.clear();
                }
                let grouped = c == b'(';
                if !cmd.words.is_empty() {
                    out.push(std::mem::replace(&mut cmd, Cmd { words: Vec::new(), grouped }));
                } else {
                    cmd.grouped |= grouped;
                }
            }
            i += 1;
            continue;
        }
        if c == b'#' && start.is_none() {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        start.get_or_insert(i);
        match c {
            b'\'' | b'"' | b'`' => quote = Some(c),
            b'\\' => i += 1,
            b'(' if opens => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    if let Some(s) = start {
        cmd.words.push((s, b.len()));
    }
    if !cmd.words.is_empty() {
        out.push(cmd);
    }
    Some(out)
}

/// The text of the first command of a shell line that runs a program, past keywords, builtins and assignments, and whether a
/// loop, condition or group stands before it. None when the line has no such command.
fn first_program(line: &str) -> Option<(&str, bool)> {
    let mut nested = false;
    for cmd in commands(line)? {
        nested |= cmd.grouped;
        let words: Vec<&str> = cmd.words.iter().map(|&(a, z)| &line[a..z]).collect();
        let mut k = 0;
        while let Some(&w) = words.get(k) {
            if OPENERS.contains(&w) || w == "!" {
                nested = true;
            } else if w == "time" || w == "exec" {
                while words.get(k + 1).is_some_and(|x| x.starts_with('-')) {
                    k += 1;
                }
            } else if !assignment(w) {
                break;
            }
            k += 1;
        }
        let Some(&head) = words.get(k) else { continue };
        nested |= matches!(head, "for" | "case" | "select");
        if NEVER.contains(&head) || SETUP.contains(&head) || head.starts_with(['<', '>']) || head.starts_with("((") {
            continue;
        }
        let end = cmd.words.last().expect("a command has words").1;
        return Some((&line[cmd.words[k].0..end], nested));
    }
    None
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
    if let Some((program, nested)) = first_program(cmd) {
        let name = step_name(program);
        // a loop, condition or group does several things: the program alone names it, without a subcommand word
        return match name.split_once(' ') {
            Some((first, _)) if nested && name != "python -c" => first.to_string(),
            _ => name,
        };
    }
    // only shell words: the name is made as before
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
                    // compiles-each-call: the pattern holds the command's heredoc word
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

/// What the table needs of a command: whether it is a check (`--check` or a recognised program, `check_name`) and pytest.
pub fn facts(cmd: Option<&str>, check: bool) -> Facts {
    // fallback: no command means an empty name
    let name = check_name(cmd.unwrap_or(""), 0);
    Facts::ran(check || name.is_some(), name.as_deref() == Some("pytest"))
}

/// The state of a command that ran to its own end, by the one table (`core::exit_cause`).
pub fn exit_state(rc: i64, cmd: Option<&str>, check: bool) -> JobState {
    classify(rc, facts(cmd, check)).state()
}

/// What a check was registered to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Pass,
    /// `--expect-fail`: the check is meant to say no.
    Fail,
}

/// How a command that ran to its own end is judged, once what was expected of it is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Plain(JobState),
    SaidNoAsExpected,
    PassedUnexpectedly,
}

impl Ending {
    /// What a state reached by the command itself means under the expectation: a no and a success swap; a broken setup
    /// and a fault are no answer, so they stay.
    pub fn of(state: JobState, expect: Expect) -> Ending {
        match (expect, state) {
            (Expect::Fail, JobState::CheckNo) => Ending::SaidNoAsExpected,
            (Expect::Fail, JobState::Done) => Ending::PassedUnexpectedly,
            (_, state) => Ending::Plain(state),
        }
    }

    pub fn state(self) -> JobState {
        match self {
            Ending::Plain(s) => s,
            Ending::SaidNoAsExpected => JobState::Done,
            Ending::PassedUnexpectedly => JobState::CheckNo,
        }
    }
}

pub const CHECK_SAID_NO: &str = "check said no";
pub const SETUP_BROKEN: &str = "setup broken";
pub const SAID_NO_AS_EXPECTED: &str = "said no, as expected";
pub const PASSED_UNEXPECTEDLY: &str = "passed unexpectedly";

/// `exit_state`, turned round for a check meant to say no: its no ends well and its success is a no. A broken setup and
/// a fault are no answer, so they stay.
pub fn ending(rc: i64, cmd: Option<&str>, check: bool, expect: Expect) -> Ending {
    Ending::of(exit_state(rc, cmd, check), expect)
}

/// `"broke"`, `"check"` or `"setup"` for a record that ended badly or was lost; None for any other state. Python's `fail_kind`,
/// which still labels the records written before `check-no` and `badsetup` had states of their own. `recorded`: the record holds
/// the cause of its exit, so it is newer than those states and `failed` means a fault.
pub fn fail_kind(state: &str, note: Option<&str>, exit: Option<&serde_json::Value>, cmd: Option<&str>, check: bool, recorded: bool) -> Option<&'static str> {
    match JobState::parse(state) {
        Some(JobState::CheckNo) => return Some("check"),
        Some(JobState::BadSetup) => return Some("setup"),
        _ => {}
    }
    if state != "failed" && state != "lost" {
        return None;
    }
    if state == "lost" || recorded {
        return Some("broke");
    }
    if note.is_some_and(|n| n.starts_with(OOM_NOTE) || n.starts_with("out of memory")) {
        return Some("broke");
    }
    let Some(ex) = exit.and_then(|v| v.as_i64()).filter(|_| exit.is_some_and(|v| v.is_i64() || v.is_u64())) else {
        return Some("broke");
    };
    // an old record's 78, 126 or 127 was never told apart: only a check's no reads "check", all else "broke"
    if ex != 0 && exit_state(ex, cmd, check) == JobState::CheckNo {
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
    fn only_129_to_192_are_signals() {
        use JobState::{CheckNo, Failed};
        // POSIX shells report signal n as 128 + n, and Linux has signals 1 to 64; cargo's "1 target failed" is an exit of its own
        let cases = [(1, true, CheckNo), (101, true, CheckNo), (193, true, CheckNo), (202, true, CheckNo), (254, true, CheckNo), (255, true, Failed),
            (128, true, Failed), (129, true, Failed), (192, true, Failed), (202, false, Failed), (-65, true, Failed)];
        for (rc, check, want) in cases {
            assert_eq!(exit_state(rc, Some("sh -c x"), check), want, "{rc} check={check}");
        }
    }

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
    fn name_of_a_shell_line_is_its_first_program() {
        // Command shapes from real job logs; each expected name is the first program the line runs, read off the line.
        let cross = r#"bash -c 'export PATH=$HOME/.cargo/bin:$HOME/.local/share/zigenv/bin:$PATH; rc=0; for t in aarch64-apple-darwin x86_64-apple-darwin; do echo "== $t"; cargo-zigbuild clippy --target $t --all-targets -- -D warnings || rc=1; done; echo "mac rc=$rc"; cargo clippy --all-targets -- -D warnings; echo "linux clippy rc=$?"; cargo test --locked --no-fail-fast --test lint; echo "test rc=$?"; exit $rc'"#;
        assert_eq!(job_name(cross), "cargo-zigbuild");
    }

    #[test]
    fn name_of_a_repeat_loop() {
        assert_eq!(job_name(r#"bash -c 'for i in $(seq 1 20); do cargo test --test systemd_e2e 2>&1 | grep -E "^test result|panicked|error" ; done'"#), "cargo");
    }

    #[test]
    fn name_of_a_timed_group() {
        assert_eq!(job_name(r#"bash -c '{ time pixi run pytest -q -m '"'"'not slow'"'"' -n 8 ; } > /tmp/x1.log 2>&1'"#), "pytest");
    }

    #[test]
    fn name_of_a_subshell() {
        assert_eq!(job_name(r#"bash -c '(uptime; for c in 1_1 6_12; do ./build/demo_cpu --case case_${c}.bin | grep -E "^TIME"; done; uptime) 2>&1 | tee run.log'"#), "uptime");
    }

    #[test]
    fn name_of_a_wait_loop() {
        assert_eq!(job_name("bash -c 'while pgrep -f mkbuild.sh >/dev/null; do sleep 5; done'"), "pgrep");
    }

    #[test]
    fn name_past_comments_tests_and_quoted_separators() {
        assert_eq!(job_name("# a note\nif [ -f x ]; then exec ./run.sh 'a;b'; fi"), "run.sh");
        assert_eq!(job_name("cd x && cargo test"), "cargo test");
        // nothing but shell words: the name stays as it was
        assert_eq!(job_name(r#"bash -c 'for i in $(seq 1 60); do echo "PROGRESS $i/60"; sleep 10; done'"#), "for");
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
        let k = |state, note, ex: serde_json::Value, cmd, check| fail_kind(state, note, Some(&ex), cmd, check, false);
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

    #[test]
    #[ignore]
    fn zz_count_names() {
        let cmds: Vec<String> = serde_json::from_str(&std::fs::read_to_string(std::env::var("NAMES_IN").unwrap()).unwrap()).unwrap();
        let names: Vec<String> = cmds.iter().map(|c| job_name(c)).collect();
        std::fs::write(std::env::var("NAMES_OUT").unwrap(), serde_json::to_string(&names).unwrap()).unwrap();
    }

    #[test]
    fn a_checks_no_and_a_broken_setup_are_not_faults() {
        // the codes are the shell's (126 not executable, 127 not found), sysexits' EX_CONFIG (78) and timeout's (124)
        use JobState::*;
        for (rc, check, want) in [
            (0, true, Done), (1, true, CheckNo), (78, true, BadSetup), (126, true, BadSetup), (127, true, BadSetup),
            (1, false, Failed), (78, false, Failed), (127, false, Failed), (124, true, Failed), (137, true, Failed), (-9, true, Failed),
        ] {
            assert_eq!(exit_state(rc, Some("sh -c x"), check), want, "{rc} check={check}");
        }
        assert_eq!(exit_state(1, Some("pytest -x"), false), CheckNo);
        // recognised checks without --check: the same rule as flagged ones; git's `fatal` is 128
        for (rc, cmd, want) in [
            (78, "pytest -x", BadSetup), (126, "pytest -x", BadSetup), (127, "pytest -x", BadSetup), (128, "git commit -m x", Failed),
            (125, "pytest -x", Failed), (2, "pytest -x", Failed),
        ] {
            assert_eq!(exit_state(rc, Some(cmd), false), want, "{rc} {cmd}");
        }
        assert_eq!(exit_state(125, Some("sh -c x"), true), Failed);
        // --expect-fail (plan/specs/expectfail.md): only a no and a success change
        for (rc, expect, want) in [
            (1, Expect::Fail, Ending::SaidNoAsExpected), (0, Expect::Fail, Ending::PassedUnexpectedly), (78, Expect::Fail, Ending::Plain(BadSetup)),
            (139, Expect::Fail, Ending::Plain(Failed)), (1, Expect::Pass, Ending::Plain(CheckNo)), (0, Expect::Pass, Ending::Plain(Done)),
        ] {
            assert_eq!(ending(rc, Some("sh -c x"), true, expect), want, "{rc} {expect:?}");
        }
        assert_eq!(fail_kind("failed", None, Some(&json!(125)), None, true, false), Some("broke"));
        assert_eq!(fail_kind("failed", None, Some(&json!(1)), None, true, true), Some("broke"), "a GPU out-of-memory check is a fault");
        let k = |s| fail_kind(s, None, Some(&json!(1)), None, false, false);
        assert_eq!((k("check-no"), k("badsetup"), k("failed")), (Some("check"), Some("setup"), Some("broke")));
    }
}
