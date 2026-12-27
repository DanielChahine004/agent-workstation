//! Plain-English view of an agent: what it is doing, what it asked, what it said (job.py `doing_phrase`, `_classify`, `plain_needs`,
//! `plain_summary`, `prompt_text`, `ask_brief`). All deterministic string mapping, no model calls.

use crate::cli::text::{job_name, path_name, shlex_join, shlex_split};
use crate::run::reason::{clip, splitlines};
use crate::web::labels::nice_job;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

/// Compile a fixed pattern once.
macro_rules! rx {
    ($p:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        re(&R, $p)
    }};
}

pub const EDIT_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit"];
const ARG_KEYS: &[&str] = &["file_path", "path", "notebook_path", "command", "pattern", "url", "description", "query"];

/// A file name as words: `score_dose.py` -> `score dose`, `README.md` -> `README`.
pub fn words(name: &str) -> String {
    let t = name.replace('\\', "/");
    let s = t.trim_end_matches('/').rsplit('/').next().expect("rsplit yields a piece");
    let s = if !s.starts_with('.') && rx!(r"\.[A-Za-z0-9]{1,5}$").is_match(s) { &s[..s.rfind('.').expect("matched a dot")] } else { s };
    let w = rx!(r"[_\-.\s]+").replace_all(s, " ");
    let w = w.trim();
    if w.is_empty() {
        name.to_string()
    } else {
        w.to_string()
    }
}

fn host_of(text: &str) -> String {
    match rx!(r#"https?://(?:[^/@\s]*@)?([^/\s:?#"']+)"#).captures(text) {
        Some(c) => {
            let h = c[1].to_lowercase();
            h.strip_prefix("www.").map_or(h.clone(), String::from) // fallback: a host that does not start with www is shown as it is
        }
        None => String::new(), // fallback: a text with no host shows empty
    }
}

/// `Path(tok)`'s base name, lower case, without `.exe`.
fn base(tok: &str) -> String {
    let t = tok.replace('\\', "/");
    let b = t.rsplit('/').next().expect("rsplit yields a piece").to_lowercase();
    b.strip_suffix(".exe").map_or(b.clone(), String::from) // fallback: a name that does not end in exe is shown as it is
}

/// Python's `shlex.split(s, posix=False)` (whitespace split; a token that starts with a quote ends at the closing quote).
fn shlex_non_posix(s: &str) -> Result<Vec<String>, String> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let mut quote: Option<char> = None;
    let mut word = false;
    for c in s.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                out.push(std::mem::take(&mut cur));
                quote = None;
            }
        } else if word {
            if c.is_whitespace() {
                out.push(std::mem::take(&mut cur));
                word = false;
            } else {
                cur.push(c);
            }
        } else if c.is_whitespace() {
        } else if c == '\'' || c == '"' {
            cur.push(c);
            quote = Some(c);
        } else {
            cur.push(c);
            word = true;
        }
    }
    if quote.is_some() {
        return Err("No closing quotation".into());
    }
    if word {
        out.push(cur);
    }
    Ok(out)
}

fn tokens(s: &str, ps: bool) -> Vec<String> {
    let r = if ps { shlex_non_posix(s) } else { shlex_split(s) };
    // fallback: Python does the same: text shlex cannot split is split on blanks with quotes taken out
    let t = r.unwrap_or_else(|_| s.replace(['\'', '"'], " ").split_whitespace().map(String::from).collect());
    if ps {
        t.into_iter().map(|x| if x.chars().count() > 1 && x.starts_with(['\'', '"']) && x.chars().next() == x.chars().last() { x[1..x.len() - 1].to_string() } else { x }).collect()
    } else {
        t
    }
}

/// Statements of a shell command: split on `;`, `&&`, `||`, `|` and newlines outside quotes; heredoc bodies are dropped.
fn split_stmts(cmd: &str) -> Vec<String> {
    let c: Vec<char> = cmd.chars().collect();
    let n = c.len();
    let (mut out, mut cur): (Vec<String>, String) = (vec![], String::new());
    let mut q: Option<char> = None;
    let mut doc: Option<String> = None;
    let mut i = 0;
    let starts = |i: usize, p: &str| p.chars().enumerate().all(|(k, ch)| c.get(i + k) == Some(&ch));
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
            // `<<-?\s*(['"]?)([A-Za-z_]\w*)\1`
            let mut j = i + 2;
            if c.get(j) == Some(&'-') {
                j += 1;
            }
            while c.get(j).is_some_and(|x| x.is_whitespace()) {
                j += 1;
            }
            let qc = c.get(j).copied().filter(|x| *x == '\'' || *x == '"');
            if qc.is_some() {
                j += 1;
            }
            let s0 = j;
            if c.get(j).is_some_and(|x| x.is_alphabetic() && x.is_ascii() || *x == '_') {
                j += 1;
                while c.get(j).is_some_and(|x| x.is_alphanumeric() || *x == '_') {
                    j += 1;
                }
                let name: String = c[s0..j].iter().collect();
                if qc.is_none() || c.get(j) == qc.as_ref() {
                    if qc.is_some() {
                        j += 1;
                    }
                    doc = Some(name);
                    cur.push(' ');
                    i = j;
                    continue;
                }
            }
            cur.push(ch);
        } else if ch == '\n' || ch == ';' || ch == '|' || starts(i, "&&") {
            if ch == '\n' {
                if let Some(d) = doc.take() {
                    // the first later line that is only the delimiter (blanks allowed around it)
                    let rest: String = c[i + 1..].iter().collect();
                    let mut off = 0;
                    let mut end = None;
                    for line in rest.split('\n') {
                        if line.trim_matches([' ', '\t']) == d {
                            end = Some(off + line.len());
                            break;
                        }
                        off += line.len() + 1;
                    }
                    i = match end {
                        Some(e) => i + 1 + rest[..e].chars().count(),
                        None => n,
                    };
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

const SETUP_CMDS: &[&str] = &[
    "cd", "pushd", "popd", "export", "source", ".", "set", "mkdir", "echo", "printf", "ulimit", "umask", "unset", "trap", "true", "false", ":", "sleep", "[", "[[", "test", "exit",
    "wait", "hash", "alias", "shopt", "date", "pwd", "clear", "set-location", "start-sleep", "write-host", "write-output",
];
const OPT_VAL: &[&str] = &["-n", "-c", "-u", "-g", "-p", "-C", "-e", "-o", "-i", "--manifest-path", "--environment", "--project"];
const LAUNCH: &[&str] = &["nice", "ionice", "nohup", "setsid", "stdbuf", "time", "sudo", "command", "exec", "env", "taskset", "chrt"];
const RUNNERS: &[&str] = &["pixi", "uv", "conda", "mamba", "micromamba", "poetry"];
const LOOK: &[&str] = &[
    "ls", "ll", "la", "cat", "head", "tail", "grep", "egrep", "fgrep", "rg", "ag", "find", "sed", "awk", "wc", "stat", "file", "du", "df", "tree", "less", "more", "sort", "uniq", "cut",
    "tr", "xxd", "od", "readlink", "realpath", "basename", "dirname", "diff", "cmp", "zcat", "md5sum", "sha256sum", "nl", "tac", "get-childitem", "gci", "dir", "get-content", "gc",
    "select-string", "sls", "test-path", "get-item", "get-location",
];
const LOOK2: &[&str] = &["resolve-path", "measure-object", "type"];
const BUILD: &[&str] = &["cmake", "ninja", "make", "gmake", "gcc", "g++", "cc", "c++", "clang", "clang++", "nvcc", "meson", "bazel", "msbuild"];
const TEX: &[&str] = &["latex", "pdflatex", "xelatex", "lualatex", "tectonic", "latexmk", "bibtex", "biber"];
const TESTS: &[&str] = &["pytest", "py.test", "ctest", "tox"];
const PKG_VERBS: &[&str] = &["install", "add", "update", "upgrade", "sync", "i", "remove"];
const PKG: &[&str] = &["pip", "pip3", "conda", "mamba", "micromamba", "pixi", "poetry", "apt", "apt-get", "npm", "yarn", "pnpm", "cargo", "brew"];
const SCRIPT_EXTS: &[&str] = &[".sh", ".py", ".jl", ".r", ".m", ".js", ".pl", ".rb", ".bash"];
const JOB_SUBS: &[&str] = &["ls", "top", "json", "du", "prune", "run", "wait", "logs", "show", "stop", "pause", "resume", "serve"];

fn git_phrase(v: &str) -> Option<&'static str> {
    Some(match v {
        "commit" => "committing",
        "push" => "pushing",
        "pull" => "pulling",
        "fetch" => "fetching",
        "diff" => "checking changes",
        "status" => "checking status",
        "log" | "show" | "blame" => "reading history",
        "checkout" | "switch" => "switching branch",
        "rebase" => "rebasing",
        "merge" => "merging",
        "add" => "staging changes",
        "stash" => "stashing changes",
        "clone" => "cloning",
        "branch" => "checking branches",
        "reset" | "restore" => "undoing changes",
        "cherry-pick" => "cherry-picking",
        "tag" => "tagging",
        _ => return None,
    })
}

/// Drops launchers from the front of a tokenised command. -> (tokens, via wsl.exe, inner `bash -c` string).
fn strip_wrappers(mut t: Vec<String>) -> (Vec<String>, bool, Option<String>) {
    let mut wsl = false;
    for _ in 0..16 {
        if t.is_empty() {
            break;
        }
        let b = base(&t[0]);
        if rx!(r"^[A-Za-z_]\w*=.*$").is_match(&t[0]) || t[0] == "&" || t[0] == "!" || ["until", "while", "if", "then", "do", "else", "elif"].contains(&b.as_str()) {
            t.remove(0);
        } else if b == "timeout" {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                i += if ["-s", "-k", "--signal", "--kill-after"].contains(&t[i].as_str()) { 2 } else { 1 };
            }
            t = t.get(i + 1..).map(<[String]>::to_vec).unwrap_or_default(); // fallback: an index past the end gives the empty rest, as a Python slice
        } else if b == "wsl" {
            wsl = true;
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                if t[i] == "--" {
                    i += 1;
                    break;
                }
                i += if ["-d", "--distribution", "-u", "--user", "--cd"].contains(&t[i].as_str()) { 2 } else { 1 };
            }
            t = t.get(i..).map(<[String]>::to_vec).unwrap_or_default(); // fallback: an index past the end gives the empty rest, as a Python slice
        } else if ["bash", "sh", "zsh", "dash"].contains(&b.as_str()) {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                if rx!(r"^-[a-z]*c[a-z]*$").is_match(&t[i]) && i + 1 < t.len() {
                    return (vec![], wsl, Some(t[i + 1].clone()));
                }
                i += 1;
            }
            t = t.get(i..).map(<[String]>::to_vec).unwrap_or_default(); // fallback: an index past the end gives the empty rest, as a Python slice
        } else if LAUNCH.contains(&b.as_str()) || b == "xvfb-run" {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                i += if (OPT_VAL.contains(&t[i].as_str()) || t[i] == "--name") && !t[i].contains('=') { 2 } else { 1 };
            }
            t = t.get(i..).map(<[String]>::to_vec).unwrap_or_default(); // fallback: an index past the end gives the empty rest, as a Python slice
        } else if RUNNERS.contains(&b.as_str()) && t.len() > 1 && t[1] == "run" {
            let mut i = 2;
            while i < t.len() && t[i].starts_with('-') {
                i += if (OPT_VAL.contains(&t[i].as_str()) || t[i] == "--name") && !t[i].contains('=') { 2 } else { 1 };
            }
            t = t.get(i..).map(<[String]>::to_vec).unwrap_or_default(); // fallback: an index past the end gives the empty rest, as a Python slice
        } else {
            break;
        }
    }
    (t, wsl, None)
}

fn generic_script(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let stem = words(&p);
    rx!(r"(?i)/(scratchpad|tmp|temp)/").is_match(&p)
        || stem.chars().count() <= 2
        || rx!(r"^[a-z]{1,2}[0-9]+$").is_match(&stem)
        || rx!(r"(?i)^(run|test|tmp|script|foo|bar|x|go|do|a|b|c)[0-9]*$").is_match(&stem)
}

fn run_script(path: &str) -> String {
    if generic_script(path) {
        "Running a script".into()
    } else {
        format!("Running {}", words(path))
    }
}

/// First token from `i` on that is not an option (nor the value after `-n`, `--lines`, `--by`, `--why`, `--name`).
fn job_ref(t: &[String], i: usize) -> Option<String> {
    let mut skip = false;
    for x in &t[i.min(t.len())..] {
        if skip {
            skip = false;
        } else if ["-n", "--lines", "--by", "--why", "--name"].contains(&x.as_str()) {
            skip = true;
        } else if !x.starts_with('-') {
            return Some(x.clone());
        }
    }
    None
}

/// `(phrase, job ref, phrase format for the ref)`.
pub type Class = (String, Option<String>, Option<String>);

fn plain(s: &str) -> Class {
    (s.to_string(), None, None)
}

fn job_cmd(t: &[String]) -> Class {
    let j = t.iter().position(|x| base(x) == "job").expect("the caller found a job word");
    let sub = t[j + 1..].iter().find(|x| JOB_SUBS.contains(&x.as_str()) || x.as_str() == "mcp").cloned();
    if sub.as_deref() == Some("run") {
        let dd = if t[j..].iter().any(|x| x == "--") { t.iter().position(|x| x == "--") } else { None };
        let upto = dd.unwrap_or(t.len()); // fallback: no `--` in a `job run` command means the whole command is looked through
        let mut name = None;
        for i in j..upto.max(j) {
            if t[i] == "--name" && i + 1 < t.len() {
                name = Some(nice_job(Some(&t[i + 1])));
            }
        }
        if name.is_none() {
            if let Some(d) = dd.filter(|d| d + 1 < t.len()) {
                name = Some(nice_job(Some(&job_name(&shlex_join(&t[d + 1..])))));
            }
        }
        return (name.map_or("Starting a job".to_string(), |n| format!("Starting job: {n}")), None, None); // fallback: a job start with no name shows a generic phrase
    }
    let k = match &sub {
        Some(s) => t[j..].iter().position(|x| x == s).expect("sub was found in t") + j + 1,
        None => t.len(),
    };
    let sref = if matches!(sub.as_deref(), Some("wait" | "logs" | "show" | "stop" | "pause" | "resume")) { job_ref(t, k) } else { None };
    let fmt = match sub.as_deref() {
        Some("wait") => Some("Waiting on {}"),
        Some("logs" | "show") => Some("Checking {}"),
        Some("stop") => Some("Stopping {}"),
        Some("pause") => Some("Pausing {}"),
        Some("resume") => Some("Resuming {}"),
        _ => None, // fallback: any other job verb has no phrase
    };
    match (sref, fmt) {
        (Some(r), Some(f)) => ("Checking jobs".into(), Some(r), Some(f.into())),
        _ => plain("Checking jobs"),
    }
}

enum Step {
    Setup,
    Hit(Class),
    Nothing,
}

fn classify_stmt(st: &str, wrapped: bool, ps: bool, depth: u32) -> Step {
    let t0 = tokens(st, ps);
    let redirect = t0.iter().any(|x| (x == ">" || x == ">>" || rx!(r"^>{1,2}[^&]").is_match(x)) && !x.contains("/dev/null"));
    let (t, wsl, inner) = strip_wrappers(t0.clone());
    let wrapped = wrapped || wsl;
    if let Some(i) = inner {
        return Step::Hit(classify(&i, wrapped, ps, depth + 1));
    }
    if t.is_empty() {
        return Step::Nothing;
    }
    let b = base(&t[0]);
    let hit = |p: &str| Step::Hit(plain(p));
    if ["cat", "echo", "printf", "tee"].contains(&b.as_str()) && redirect {
        return hit("Writing a file");
    }
    if SETUP_CMDS.contains(&b.as_str()) || t[0].starts_with('$') {
        return Step::Setup;
    }
    if b == "job" {
        return Step::Hit(job_cmd(&t));
    }
    if t0.iter().any(|x| x.starts_with("--screenshot")) {
        return hit("Taking a screenshot");
    }
    if b == "git" {
        let mut i = 1;
        while i < t.len() && t[i].starts_with('-') {
            i += if ["-C", "-c", "--git-dir", "--work-tree"].contains(&t[i].as_str()) { 2 } else { 1 };
        }
        let v = t.get(i).map_or("", String::as_str); // fallback: a missing word is empty text
        return match git_phrase(v) {
            Some(p) => Step::Hit(plain(&format!("Git: {p}"))),
            None => hit("Using git"),
        };
    }
    if b == "gh" {
        return hit(if t.len() > 1 && t[1] == "pr" { "Checking pull requests" } else { "Using GitHub" });
    }
    let second = t.get(1).map(String::as_str);
    if TESTS.contains(&b.as_str()) || (["cargo", "go", "npm", "yarn", "pnpm", "make", "dotnet"].contains(&b.as_str()) && matches!(second, Some("test" | "check"))) {
        return hit("Running tests");
    }
    if rx!(r"^(python[\d.]*|py)$").is_match(&b) {
        let mut i = 1;
        while i < t.len() && t[i].starts_with('-') && !["-m", "-c", "-"].contains(&t[i].as_str()) {
            i += if t[i] == "-X" || t[i] == "-W" { 2 } else { 1 };
        }
        if i >= t.len() || t[i] == "-c" || t[i] == "-" {
            return hit("Running a Python snippet");
        }
        if t[i] == "-m" && i + 1 < t.len() {
            let m = &t[i + 1];
            if ["pytest", "unittest", "nose", "tox"].contains(&m.as_str()) {
                return hit("Running tests");
            }
            if m == "pip" {
                return hit(if t.get(i + 2).is_some_and(|x| PKG_VERBS.contains(&x.as_str()) || x == "uninstall") { "Installing packages" } else { "Checking packages" });
            }
            return Step::Hit(plain(&format!("Running {}", words(m.rsplit('.').next().expect("rsplit yields a piece")))));
        }
        if rx!(r"(?i)^(test[_-]|.*[_-]test\.)").is_match(&base(&t[i])) {
            return hit("Running tests");
        }
        return Step::Hit(plain(&run_script(&t[i])));
    }
    if BUILD.contains(&b.as_str()) || b == "xcodebuild" || (["cargo", "go", "npm", "yarn", "pnpm", "dotnet"].contains(&b.as_str()) && matches!(second, Some("build" | "run")) && (b != "npm" || t.iter().any(|x| x == "build"))) {
        return hit("Building");
    }
    if TEX.contains(&b.as_str()) || b == "makeindex" || b == "pandoc" {
        return hit("Building the document");
    }
    if (PKG.contains(&b.as_str()) || ["dnf", "winget", "uv"].contains(&b.as_str())) && t.len() > 1 {
        let v = t[1..t.len().min(4)].iter().find(|x| !x.starts_with('-')).map_or("", String::as_str); // fallback: no word without a dash is empty text
        if PKG_VERBS.contains(&v) || v == "uninstall" || (b == "uv" && t[1..t.len().min(3)].iter().any(|x| x == "pip")) {
            return hit("Installing packages");
        }
        if ["pip", "pip3", "conda", "mamba", "micromamba", "pixi"].contains(&b.as_str()) && ["list", "show", "freeze", "info", "search"].contains(&v) {
            return hit("Checking packages");
        }
    }
    if ["curl", "wget", "invoke-webrequest", "iwr", "invoke-restmethod", "irm"].contains(&b.as_str()) {
        let h = host_of(&t0.join(" "));
        return Step::Hit(plain(&if h == "localhost" || h == "127.0.0.1" {
            "Calling a local server".to_string()
        } else if h.is_empty() {
            "Fetching a web page".to_string()
        } else {
            format!("Fetching {h}")
        }));
    }
    if ["systemctl", "journalctl", "loginctl", "get-service", "restart-service", "start-service", "stop-service"].contains(&b.as_str()) {
        return hit("Managing services");
    }
    if b == "sed" && t[1..].iter().any(|x| x.starts_with("-i") || x == "--in-place") {
        return hit("Editing files");
    }
    if LOOK.contains(&b.as_str()) || LOOK2.contains(&b.as_str()) {
        return hit("Looking at files");
    }
    if ["cp", "mv", "rm", "chmod", "chown", "touch", "ln", "rsync", "copy-item", "move-item", "remove-item", "new-item", "set-content", "add-content", "out-file", "rename-item"].contains(&b.as_str()) {
        return hit("Managing files");
    }
    if ["tar", "unzip", "zip", "gzip", "gunzip", "7z", "expand-archive", "compress-archive"].contains(&b.as_str()) {
        return hit("Packing files");
    }
    if ["ps", "pgrep", "top", "htop", "tasklist", "get-process"].contains(&b.as_str()) {
        return hit("Checking processes");
    }
    if ["kill", "pkill", "killall", "taskkill", "stop-process"].contains(&b.as_str()) {
        return hit("Stopping a process");
    }
    if b == "nvidia-smi" {
        return hit("Checking the GPU");
    }
    if b == "docker" || b == "podman" {
        return hit("Using Docker");
    }
    if ["ssh", "scp", "sftp"].contains(&b.as_str()) {
        return hit("Using a remote machine");
    }
    if b == "tailscale" {
        return hit("Checking the network");
    }
    if b == "wsl" {
        return hit("Managing WSL");
    }
    if ["node", "julia", "rscript", "perl", "ruby", "octave", "matlab"].contains(&b.as_str()) && t.len() > 1 {
        if let Some(s) = t[1..].iter().find(|x| !x.starts_with('-')) {
            if SCRIPT_EXTS.iter().any(|e| s.to_lowercase().ends_with(e)) {
                return Step::Hit(plain(&run_script(s)));
            }
        }
    }
    if SCRIPT_EXTS.iter().any(|e| t[0].to_lowercase().ends_with(e)) || (t[0].starts_with("./") && b.contains('.')) {
        return Step::Hit(plain(&run_script(&t[0])));
    }
    if wrapped {
        hit("Running a command in WSL")
    } else {
        Step::Nothing
    }
}

/// The phrase, job ref and ref format of a shell command, looking past launchers and setup steps to the first real step.
pub fn classify(cmd: &str, wrapped: bool, ps: bool, depth: u32) -> Class {
    let generic = || plain(&format!("Running a command{}", if wrapped { " in WSL" } else { "" }));
    if depth > 3 {
        return generic();
    }
    for st in split_stmts(cmd) {
        if let Step::Hit(c) = classify_stmt(&st, wrapped, ps, depth) {
            return c;
        }
    }
    generic()
}

fn mcp_phrase(tool: &str) -> String {
    let parts: Vec<&str> = tool.splitn(3, "__").collect();
    let (server, name) = if parts.len() == 3 { (parts[1], parts[2]) } else { ("", tool) };
    let sl = server.to_lowercase();
    if (sl == "ccd_turn" && name == "wrap_up") || (sl == "ccd_turn" && name == "update_plan") {
        return if name == "wrap_up" { "Wrapping up".into() } else { "Planning".into() };
    }
    if sl.contains("browser") || sl.contains("chrome") {
        return "Using the browser".into();
    }
    if sl.contains("computer") {
        return "Using the desktop".into();
    }
    let sv = if rx!(r"^[0-9a-f]{8}-[0-9a-f-]{27}$").is_match(&sl) {
        "a connector".to_string()
    } else if sl.starts_with("ccd") {
        "the Claude app".to_string()
    } else {
        rx!(r"[_\-]+").replace_all(server, " ").into_owned()
    };
    format!("Using {sv} ({})", rx!(r"[_-]+").replace_all(name, " "))
}

fn str_of<'a>(inp: &'a Value, k: &str) -> &'a str {
    // fallback: Python's `s(k)`: a missing or non-text input value reads as empty
    inp.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The phrase of a question that was asked and is no longer pending: nothing may read as still asking.
pub const ASKED: &str = "Asked you a question";

/// [`doing_phrase`] for a step that is `pending` or over.
pub fn step_phrase(tool: &str, inp: &Value, jobs: &[Value], pending: bool) -> String {
    if tool == "AskUserQuestion" && !pending {
        return ASKED.into();
    }
    doing_phrase(tool, inp, jobs)
}

/// What an agent is doing, in plain words, from a tool call. `jobs` resolves job ids/names in `job wait`.
pub fn doing_phrase(tool: &str, inp: &Value, jobs: &[Value]) -> String {
    let t = tool;
    let s = |k: &str| str_of(inp, k);
    if EDIT_TOOLS.contains(&t) {
        let f = if s("file_path").is_empty() { s("notebook_path") } else { s("file_path") };
        return if f.is_empty() { "Editing a file".into() } else { clip(&format!("Editing {}", words(f)), 70) };
    }
    match t {
        "Read" => {
            let f = if s("file_path").is_empty() { s("notebook_path") } else { s("file_path") };
            if f.is_empty() { "Reading a file".into() } else { clip(&format!("Reading {}", words(f)), 70) }
        }
        "Grep" | "Glob" => "Searching the code".into(),
        "LS" => "Looking at files".into(),
        "WebSearch" => "Searching the web".into(),
        "WebFetch" => {
            let h = host_of(s("url"));
            if h.is_empty() { "Reading a web page".into() } else { format!("Reading {h}") }
        }
        "Agent" | "Task" => {
            let d = s("description");
            if d.is_empty() { "Delegating to a helper agent".into() } else { clip(&format!("Delegating: {d}"), 70) }
        }
        "TodoWrite" | "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" | "EnterPlanMode" => "Planning".into(),
        "AskUserQuestion" => "Asking you a question".into(),
        "ExitPlanMode" => "Showing you a plan".into(),
        "Skill" => {
            if s("skill").is_empty() { "Using a skill".into() } else { clip(&format!("Using the {} skill", words(s("skill"))), 70) }
        }
        "Monitor" | "BashOutput" | "KillShell" | "TaskOutput" | "TaskStop" => "Checking a background task".into(),
        "ToolSearch" => "Looking up tools".into(),
        "SendMessage" => "Messaging another session".into(),
        x if x.starts_with("mcp__") => clip(&mcp_phrase(x), 70),
        "Bash" | "PowerShell" => {
            let cmd: String = s("command").chars().take(1200).collect();
            let (text, r, fmt) = classify(&cmd, false, t == "PowerShell", 0);
            if let (Some(r), Some(fmt)) = (r, fmt) {
                if let Some(j) = job_by_ref(&r, jobs) {
                    return clip(&fmt.replace("{}", &nice_job(j.get("name").and_then(Value::as_str))), 70);
                }
            }
            clip(&text, 70)
        }
        "" => "Working".into(),
        x => clip(&format!("Using {}", rx!(r"[_-]+").replace_all(x, " ")), 70),
    }
}

/// A job named by id, unique id fragment (4 or more characters) or name (the newest, preferring a live one).
pub fn job_by_ref<'a>(r: &str, jobs: &'a [Value]) -> Option<&'a Value> {
    if r.is_empty() {
        return None;
    }
    let id = |j: &Value| j.get("id").and_then(Value::as_str).unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let mut hit: Vec<&Value> = jobs.iter().filter(|j| id(j) == r).collect();
    if hit.is_empty() && r.chars().count() >= 4 {
        hit = jobs.iter().filter(|j| id(j).starts_with(r) || id(j).ends_with(r)).collect();
        if hit.len() > 1 {
            return None;
        }
    }
    if hit.is_empty() {
        hit = jobs.iter().filter(|j| j.get("name").and_then(Value::as_str) == Some(r)).collect();
        let live: Vec<&Value> = hit.iter().copied().filter(|j| is_live(j)).collect();
        hit = if live.is_empty() { hit.last().copied().into_iter().collect() } else { live };
    }
    hit.first().copied()
}

pub const LIVE: &[&str] = &crate::core::record::LIVE;

pub fn is_live(j: &Value) -> bool {
    j.get("state").and_then(Value::as_str).is_some_and(|s| LIVE.contains(&s))
}

fn needs_tool(t: &str) -> Option<&'static str> {
    Some(match t {
        "Bash" | "PowerShell" => "run a command",
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "edit a file",
        "Read" => "read a file",
        "WebFetch" | "WebSearch" => "use the web",
        "Agent" | "Task" => "start a helper agent",
        _ => return None,
    })
}

/// The hook message in plain words: `Claude needs your permission to use Bash` -> `Wants to run a command — approve?`.
pub fn plain_needs(msg: &str) -> String {
    let m = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(c) = rx!(r"(?i)^claude needs your permission to use (\S+?)\.?$").captures(&m) {
        let tool = &c[1];
        let what = match needs_tool(tool) {
            Some(w) => w.to_string(),
            None if tool.starts_with("mcp__") => {
                let p = mcp_phrase(tool);
                let tail: String = p.chars().skip(6).collect();
                format!("use {}", tail.split(" (").next().expect("split yields a piece"))
            }
            None => format!("use {}", rx!(r"[_-]+").replace_all(tool, " ")),
        };
        return format!("Wants to {what} — approve?");
    }
    if rx!(r"(?i)waiting for your input|needs your (input|attention)").is_match(&m) {
        return "Waiting for your answer.".into();
    }
    clip(&m, 160)
}

/// First sentence of an assistant message with the markdown taken off, at most `n` characters.
pub fn plain_summary(text: &str, n: usize) -> String {
    let t = strip_fences(text);
    for para in rx!(r"\n\s*\n").split(&t) {
        let mut lines = vec![];
        for ln in splitlines(para) {
            let ln = ln.trim();
            if ln.starts_with(['|', '#']) || !rx!(r"[A-Za-z]{3}").is_match(ln) {
                continue;
            }
            let ln = rx!(r"^(>\s*|[-*+]\s+|\d+[.)]\s+)").replace(ln, "");
            let ln = rx!(r"\[([^\]]*)\]\([^)]*\)").replace_all(&ln, "$1");
            let ln = rx!(r"\*\*|__|`|~~").replace_all(&ln, "");
            let ln = strip_single_star(&ln);
            lines.push(ln);
        }
        let p = lines.join(" ");
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        return clip(&first_sentence(p), n);
    }
    String::new()
}

/// `re.sub(r"```.*?(```|$)", "\n\n", text, flags=re.S)`: a fenced block, closed or open to the end, becomes a paragraph break.
fn strip_fences(t: &str) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some(i) = rest.find("```") {
        out.push_str(&rest[..i]);
        out.push_str("\n\n");
        let after = &rest[i + 3..];
        match after.find("```") {
            Some(j) => rest = &after[j + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `re.sub(r"(?<!\w)\*(\S[^*]*?)\*(?!\w)", r"\1", s)`
fn strip_single_star(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let word = |x: char| x.is_alphanumeric() || x == '_';
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '*' && (i == 0 || !word(c[i - 1])) && c.get(i + 1).is_some_and(|x| !x.is_whitespace() && *x != '*') {
            // lazy: the first closing `*` after at least one character that is not followed by a word character
            let mut j = i + 2;
            let mut found = None;
            while j < c.len() {
                if c[j] == '*' {
                    if !c.get(j + 1).is_some_and(|x| word(*x)) {
                        found = Some(j);
                        break;
                    }
                    break;
                }
                j += 1;
            }
            if let Some(j) = found {
                out.extend(&c[i + 1..j]);
                i = j + 1;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// The text up to the first sentence end: `(?<![A-Z]\.)(?<!\be\.g\.)(?<!\bi\.e\.)(?<!\betc\.)(?<=[.!?])\s+(?=[A-Z0-9"'(])`.
fn first_sentence(p: &str) -> String {
    let c: Vec<char> = p.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_whitespace() && i > 0 && matches!(c[i - 1], '.' | '!' | '?') {
            let mut j = i;
            while j < c.len() && c[j].is_whitespace() {
                j += 1;
            }
            // the whole run of blanks is the separator; the character after it must open a sentence
            if j < c.len() && (c[j].is_ascii_uppercase() || c[j].is_ascii_digit() || matches!(c[j], '"' | '\'' | '(')) {
                let before: String = c[..i].iter().collect();
                let abbr = (before.len() >= 2 && c[i - 1] == '.' && c[i - 2].is_ascii_uppercase() && (i < 3 || c[i - 3] != '.'))
                    || ends_word(&before, "e.g.")
                    || ends_word(&before, "i.e.")
                    || ends_word(&before, "etc.");
                if !abbr {
                    return c[..i].iter().collect();
                }
            }
        }
        i += 1;
    }
    p.to_string()
}

/// `(?<!\bX)` for an abbreviation X: the text ends with X and the character before X is not a word character.
fn ends_word(before: &str, x: &str) -> bool {
    if !before.ends_with(x) {
        return false;
    }
    let head = &before[..before.len() - x.len()];
    !head.chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// The text of a real user prompt, else None: tool results, meta lines, wrappers (anything starting with `<` or `[`), compact
/// summaries and interrupts are not prompts.
pub fn prompt_text(c: &Value) -> Option<String> {
    let text = match c {
        Value::Array(a) => {
            if a.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return None;
            }
            a.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n")
        }
        Value::String(s) => s.clone(),
        _ => return None,
    };
    let c = text.trim();
    if c.is_empty() || c.starts_with(['<', '[']) || c.starts_with("This session is being continued") || c.starts_with("Caveat:") {
        return None;
    }
    Some(c.to_string())
}

/// The first line of a real user prompt, else None.
pub fn first_prompt_line(c: &Value) -> Option<String> {
    let mut p = prompt_text(c)?;
    if let Some(m) = rx!(r"^/[\w:.-]+(?:\s|$)").find(&p) {
        // the command name (`/loop 5m ...`) is noise; keep the lookahead character out of the cut
        let cut = p[..m.end()].trim_end().len();
        p = p[cut..].trim().to_string();
    }
    let line = splitlines(&p).into_iter().map(str::trim).find(|x| !x.is_empty()).unwrap_or(""); // fallback: a prompt with no line has no first line
    if line.is_empty() {
        None
    } else {
        Some(clip(line, 120))
    }
}

/// An AskUserQuestion tool input cut down for the page: up to 4 questions of up to 6 options, text clipped.
pub fn ask_brief(inp: &Value) -> Value {
    let mut out = vec![];
    let qs = inp.get("questions").and_then(Value::as_array).map_or(&[][..], Vec::as_slice); // fallback: an input with no questions list has no questions
    for q in qs.iter().take(4) {
        if !q.is_object() || q.get("question").map(py_str).unwrap_or_default().trim().is_empty() { // fallback: a question with no text is skipped, as Python's `str(q.get('question') or '')`
            continue;
        }
        let mut opts = vec![];
        let os = q.get("options").and_then(Value::as_array).map_or(&[][..], Vec::as_slice); // fallback: a question with no options list has no options
        for o in os.iter().take(6) {
            let (label, desc) = if o.is_object() { (o.get("label"), o.get("description")) } else { (Some(o), None) };
            if let Some(l) = label.and_then(Value::as_str).filter(|l| !l.trim().is_empty()) {
                let d = desc.and_then(Value::as_str).unwrap_or(""); // fallback: an option with no description has none
                opts.push(json!({"label": clip(l, 80), "description": clip(d, 200)}));
            }
        }
        let header = q.get("header").map(py_str).unwrap_or_default(); // fallback: a question with no header has none
        out.push(json!({"question": clip(&py_str(&q["question"]), 400), "header": clip(&header, 40), "multi": truthy(q.get("multiSelect")), "options": opts}));
    }
    Value::Array(out)
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Where a screenshot came from, in a word or two.
pub fn shot_tool(name: Option<&str>) -> &'static str {
    let n = name.unwrap_or(""); // fallback: a tool result of no tool is shown as `Screenshot`
    if n.contains("Browser") || n.contains("chrome") {
        "Browser"
    } else if n.contains("computer") {
        "Screen"
    } else if n == "Read" || n == "Bash" {
        "Image file"
    } else if n.is_empty() || n == "?" {
        "Screenshot"
    } else {
        "Tool image"
    }
}

/// One tool input kept for `doing`: the text keys, cut to their limits (job.py `_KEEP`).
pub fn keep_inputs(inp: &Value) -> Value {
    let mut m = Map::new();
    for (k, n) in [("file_path", 300), ("notebook_path", 300), ("command", 1200), ("url", 300), ("description", 120), ("skill", 60)] {
        if let Some(s) = inp.get(k).and_then(Value::as_str) {
            m.insert(k.into(), Value::String(s.chars().take(n).collect()));
        }
    }
    Value::Object(m)
}

/// The short argument shown with a tool call (job.py `_arg`).
pub fn arg_of(inp: &Value) -> String {
    let Some(o) = inp.as_object() else { return String::new() }; // fallback: an input that is not an object has no description
    let pick = ARG_KEYS.iter().find_map(|k| o.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty())).or_else(|| o.values().find_map(|v| v.as_str().filter(|s| !s.trim().is_empty())));
    let v = pick.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "); // fallback: a tool input with no text shows no argument
    if v.chars().count() <= 90 {
        v
    } else {
        format!("{}…", v.chars().take(89).collect::<String>())
    }
}

/// A file's last path part, for display.
pub fn last_part(p: &str) -> &str {
    path_name(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Every expected value below was produced by running job.py's own function (`_classify`, `doing_phrase`, `plain_summary`,
    // `plain_needs`, `_first_prompt_line`) on the same input at Python main 366f830.
    fn classify_cases() -> Vec<(&'static str, &'static str, Option<&'static str>, Option<&'static str>)> {
        vec![
            ("cd x && pytest -q", "Running tests", None, None),
            ("git commit -m 'x'", "Git: committing", None, None),
            ("python3 -m pytest tests", "Running tests", None, None),
            ("python score_dose.py --a 1", "Running score dose", None, None),
            ("job wait 0101-100000-aaa1", "Checking jobs", Some("0101-100000-aaa1"), Some("Waiting on {}")),
            ("ssh host ls", "Using a remote machine", None, None),
            ("timeout 5 ls -la /tmp", "Looking at files", None, None),
            ("pixi run --manifest-path m cmake --build build", "Building", None, None),
            ("wsl.exe -d Ubuntu -- bash -lc 'python3 s.py'", "Running a script", None, None),
            ("cat <<EOF\nhello\nEOF\npytest", "Looking at files", None, None),
            ("curl -s http://localhost:8765/api/status", "Calling a local server", None, None),
            ("echo hi > out.txt", "Writing a file", None, None),
            ("for i in 1 2; do sleep 1; done", "Running a command", None, None),
            ("gh pr list", "Checking pull requests", None, None),
            ("export A=1 ; ./run.sh", "Running a script", None, None),
            ("python -c 'print(1)'", "Running a Python snippet", None, None),
            ("sed -i s/a/b/ f", "Editing files", None, None),
            ("job run --why x --name my_job.py -- python x.py", "Starting job: my job", None, None),
            ("nice -n 5 python3 fit.py", "Running fit", None, None),
            ("job logs abcd -f", "Checking jobs", Some("abcd"), Some("Checking {}")),
            ("job ls", "Checking jobs", None, None),
            ("cargo test --release", "Running tests", None, None),
            ("cargo build", "Building", None, None),
            ("pip install numpy", "Installing packages", None, None),
            ("uv pip install x", "Installing packages", None, None),
            ("tar xzf a.tgz", "Packing files", None, None),
            ("nvidia-smi", "Checking the GPU", None, None),
            ("kill 123 && ls", "Stopping a process", None, None),
            ("tail -f log | grep x", "Looking at files", None, None),
            ("wget https://www.example.com/x", "Fetching example.com", None, None),
            ("docker ps", "Using Docker", None, None),
            ("./scripts/run.sh", "Running a script", None, None),
            ("python3 tmp1.py", "Running a script", None, None),
            ("python3 /x/scratchpad/run.py", "Running a script", None, None),
            ("node build.js", "Running build", None, None),
            ("make test", "Running tests", None, None),
            ("tectonic main.tex", "Building the document", None, None),
            ("a=1 b=2 python fit_model.py --x", "Running fit model", None, None),
            ("bash -c 'cd /x && pytest'", "Running tests", None, None),
            ("wsl.exe -d Ubuntu --exec /home/u/.local/bin/job run --why x -- python3 a.py", "Starting job: a", None, None),
            ("echo 'a;b' && git status", "Git: checking status", None, None),
            ("python3 - <<'EOF'\nprint(1)\nEOF", "Running a Python snippet", None, None),
            ("mytool --screenshot out.png", "Taking a screenshot", None, None),
            ("git -C /x log --oneline", "Git: reading history", None, None),
            ("gh issue list", "Using GitHub", None, None),
            ("systemctl --user status x", "Managing services", None, None),
            ("rm -rf x", "Managing files", None, None),
            ("unknowncmd arg", "Running a command", None, None),
            ("while true; do sleep 1; done", "Running a command", None, None),
            ("if [ -f x ]; then ls; fi", "Looking at files", None, None),
            ("Get-ChildItem C:\\x", "Looking at files", None, None),
            ("sleep 5", "Running a command", None, None),
            ("echo $HOME", "Running a command", None, None),
        ]
    }
    fn summary_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            ("Done. Fixed the bug in `foo.py`. Next up is tests.", "Done."),
            ("## Heading\n\nThe **fit** converged (see [plot](http://x)). e.g. this is fine. Then more.", "The fit converged (see plot). e.g. this is fine."),
            ("```python\nx=1\n```\n\nAll tests pass.", "All tests pass."),
            ("- first item here\n- second item", "first item here second item"),
            ("| a | b |\n|---|---|\n\nReal text after the table. Another.", "Real text after the table."),
            ("1. Step one is done. 2. Step two", "Step one is done."),
            ("I ran it with *emphasis* and it worked. Next sentence.", "I ran it with emphasis and it worked."),
            ("", ""),
            ("Dr. Smith said hi. Then left.", "Dr."),
            ("Result is 3.5 ms. Faster than before.", "Result is 3.5 ms."),
        ]
    }
    fn needs_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            ("Claude needs your permission to use Bash", "Wants to run a command — approve?"),
            ("Claude needs your permission to use mcp__chrome__navigate", "Wants to use the browser — approve?"),
            ("Claude needs your permission to use Foo_bar.", "Wants to use Foo bar — approve?"),
            ("Claude is waiting for your input", "Waiting for your answer."),
            ("random text   with   spaces", "random text with spaces"),
        ]
    }
    fn doing_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            ("Edit", "Editing score dose"),
            ("Read", "Reading score dose"),
            ("Grep", "Searching the code"),
            ("WebFetch", "Reading example.com"),
            ("Agent", "Delegating: find x"),
            ("mcp__claude-in-chrome__navigate", "Using the browser"),
            ("mcp__00000000-0000-4000-8000-000000000001__batch", "Using a connector (batch)"),
            ("mcp__ccd_session__x_y", "Using the Claude app (x y)"),
            ("mcp__ccd_turn__wrap_up", "Wrapping up"),
            ("Skill", "Using the long runs skill"),
            ("ToolSearch", "Looking up tools"),
            ("Foo_bar", "Using Foo bar"),
            ("Bash", "Running tests"),
            ("AskUserQuestion", "Asking you a question"),
            ("SendMessage", "Messaging another session"),
            ("", "Working"),
        ]
    }
    fn prompt_cases() -> Vec<(&'static str, Option<&'static str>)> {
        vec![
            ("Fix the bug in the parser please now thanks", Some("Fix the bug in the parser please now thanks")),
            ("/loop 5m check the thing", Some("5m check the thing")),
            ("<system-reminder>x</system-reminder>", None),
            ("", None),
            ("  hi\nsecond line", Some("hi")),
            ("This session is being continued from x", None),
            ("[Request interrupted]", None),
            ("short", Some("short")),
        ]
    }

    #[test]
    fn shell_commands_read_as_python_reads_them() {
        for (cmd, phrase, r, f) in classify_cases() {
            let got = classify(cmd, false, false, 0);
            assert_eq!((got.0.as_str(), got.1.as_deref(), got.2.as_deref()), (phrase, r, f), "{cmd:?}");
        }
    }

    #[test]
    fn summaries_needs_and_prompts() {
        for (t, want) in summary_cases() {
            assert_eq!(plain_summary(t, 140), want, "{t:?}");
        }
        for (t, want) in needs_cases() {
            assert_eq!(plain_needs(t), want, "{t:?}");
        }
        for (t, want) in prompt_cases() {
            assert_eq!(first_prompt_line(&json!(t)).as_deref(), want, "{t:?}");
        }
    }

    #[test]
    fn tool_phrases() {
        let inp = json!({"file_path": "/home/u/Code/x/score_dose.py", "url": "https://www.example.com/a", "description": "find x", "skill": "long-runs", "command": "cd x && pytest -q"});
        for (tool, want) in doing_cases() {
            assert_eq!(doing_phrase(tool, &inp, &[]), want, "{tool:?}");
        }
    }

    #[test]
    fn wait_phrase_names_the_job() {
        let jobs = vec![json!({"id": "0101-100000-aaa1", "name": "sobp_g4.py eval", "state": "running"})];
        assert_eq!(doing_phrase("Bash", &json!({"command": "job wait 0101-100000-aaa1"}), &jobs), "Waiting on sobp g4 eval");
        assert_eq!(doing_phrase("Bash", &json!({"command": "job wait nosuchjob"}), &jobs), "Checking jobs");
    }
}
