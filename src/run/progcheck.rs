//! The check `job run` makes before it registers a job: the program the command starts with, and each wrapper before it
//! (`env`, `nice`, `time`, `pixi run`), can be found on the PATH the job will have. Only what can be told for certain is
//! refused: a word the job's shell would expand, an unknown wrapper option or a changed folder leave the command unchecked.

use crate::core::{Error, Result};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};

/// One word of the command's first simple command, quotes removed.
#[derive(Debug, Clone, Default)]
struct Word {
    text: String,
    /// The shell would change it: `$`, backquote, or an unquoted pattern.
    dynamic: bool,
    /// An unquoted `$PATH`: its value is split at spaces where it is an argument.
    bare_path: bool,
    /// Unquoted leading `~`.
    tilde: bool,
    /// `NAME=value` with an unquoted name: the name.
    assigns: Option<String>,
}

impl Word {
    fn value(&self) -> &str {
        self.text.split_once('=').map_or("", |(_, v)| v) // fallback: a word without `=` has no value
    }
}

fn ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The words of the first simple command of a shell text (up to the first operator). Empty for unbalanced quotes: the
/// shell refuses such a text itself.
fn first_words(cmd: &str) -> Vec<Word> {
    words_from(&mut cmd.chars().peekable()).unwrap_or_default() // fallback: unbalanced quotes leave no word
}

/// The words of the shell text up to the next operator, which is left unread. None: unbalanced quotes.
fn words_from(it: &mut std::iter::Peekable<std::str::Chars>) -> Option<Vec<Word>> {
    let mut out = Vec::new();
    loop {
        while it.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
        if it.peek().is_none_or(|c| matches!(c, '#' | ';' | '&' | '|' | '<' | '>' | '(' | ')' | '\n')) {
            return Some(out);
        }
        let mut w = Word { tilde: it.peek() == Some(&'~'), ..Word::default() };
        let (mut quoted, mut pattern, mut stop) = (false, false, false);
        while let Some(&c) = it.peek() {
            if matches!(c, ' ' | '\t' | ';' | '&' | '|' | '<' | '>' | '(' | ')' | '\n') {
                break;
            }
            it.next();
            match c {
                '\'' => {
                    quoted = true;
                    loop {
                        match it.next() {
                            Some('\'') => break,
                            Some(x) => w.text.push(x),
                            None => return None,
                        }
                    }
                }
                '"' => {
                    quoted = true;
                    loop {
                        match it.next() {
                            Some('"') => break,
                            Some('\\') => match it.next() {
                                Some(x @ ('$' | '`' | '"' | '\\')) => w.text.push(x),
                                Some('\n') => {}
                                Some(x) => w.text.extend(['\\', x]),
                                None => return None,
                            },
                            Some(x) => {
                                w.dynamic |= x == '$' || x == '`';
                                w.text.push(x);
                            }
                            None => return None,
                        }
                    }
                }
                '\\' => {
                    quoted = true;
                    match it.next() {
                        Some('\n') => {}
                        Some(x) => w.text.push(x),
                        None => return None,
                    }
                }
                '$' | '`' => {
                    w.dynamic = true;
                    w.text.push(c);
                    let rest: String = it.clone().take(6).collect();
                    w.bare_path |= c == '$' && ((rest.starts_with("PATH") && !rest[4..].starts_with(ident)) || rest.starts_with("{PATH}"));
                    // a `$(...)` holds operators of its own: nothing after it can be read
                    if it.peek() == Some(&'(') || c == '`' {
                        stop = true;
                        break;
                    }
                }
                '=' if w.assigns.is_none() && !quoted => {
                    let name = w.text.strip_suffix('+').unwrap_or(&w.text); // fallback: a name without `+=` is the whole name
                    if name.starts_with(|c: char| ident(c) && !c.is_ascii_digit()) && name.chars().all(ident) {
                        w.assigns = Some(w.text.clone());
                    }
                    w.text.push(c);
                }
                _ => {
                    pattern |= matches!(c, '*' | '?' | '[' | '{');
                    w.text.push(c);
                }
            }
        }
        // `[`, `[[` and `{` are commands of the shell, not patterns
        w.dynamic |= pattern && !matches!(w.text.as_str(), "[" | "[[" | "{");
        out.push(w);
        if stop {
            return Some(out);
        }
    }
}

/// The words of every simple command of a shell text, with the file read by `<` and without the one written by `>`. What
/// follows unbalanced quotes is not read.
fn commands(cmd: &str) -> Vec<Vec<Word>> {
    let mut out = vec![Vec::new()];
    let mut it = cmd.chars().peekable();
    let mut written = false;
    while let Some(mut words) = words_from(&mut it) {
        if written && !words.is_empty() {
            words.remove(0);
        }
        written = false;
        out.last_mut().expect("never empty").extend(words);
        match it.peek() {
            None => break,
            Some('#') => while it.next_if(|c| *c != '\n').is_some() {},
            Some('<') => {
                it.next();
            }
            Some('>') => {
                while it.next_if(|c| matches!(c, '>' | '&' | '|')).is_some() {}
                written = true;
            }
            Some(&c) => {
                if matches!(c, ';' | '&' | '|' | '\n' | '(' | ')') {
                    it.next();
                }
                out.push(Vec::new());
            }
        }
    }
    out
}

/// `value` of a `PATH=` with `$PATH`, `$HOME` and `~` filled in; None when it holds anything else the shell would expand.
fn expand_path(value: &str, path: &str, home: &Path) -> Option<String> {
    let home = home.display().to_string();
    let parts: Vec<String> = value.split(':').map(|p| if p == "~" || p.starts_with("~/") { p.replacen('~', &home, 1) } else { p.to_string() }).collect();
    let mut s = parts.join(":");
    for (name, to) in [("PATH", path), ("HOME", home.as_str())] {
        s = s.replace(&format!("${{{name}}}"), to);
        let var = format!("${name}");
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find(&var) {
            let after = &rest[i + var.len()..];
            out.push_str(&rest[..i]);
            out.push_str(if after.starts_with(ident) { &var } else { to });
            rest = after;
        }
        out.push_str(rest);
        s = out;
    }
    (!s.contains(['$', '`'])).then_some(s)
}

/// What a command starts, after its assignments and wrappers.
enum Next {
    /// A program to find: its name, and whether a wrapper runs it (then the shell's builtins do not count).
    Program(String, bool),
    /// The words after `pixi run`.
    PixiRun(Vec<Word>),
    /// An unquoted `$PATH` given to `env`.
    SplitArgument,
}

/// The programs of the first simple command, in the order they are started, each with the PATH it is looked up on.
fn walk(words: &[Word], path: &str, home: &Path) -> Vec<(Next, String)> {
    let mut out = Vec::new();
    let mut path = path.to_string();
    let (mut i, mut external) = (0, false);
    loop {
        // the shell's own assignments, before the first program
        while let Some(w) = words.get(i).filter(|w| !external && w.assigns.is_some()) {
            match w.assigns.as_deref() {
                Some("PATH") => match expand_path(w.value(), &path, home) {
                    Some(p) => path = p,
                    None => return out,
                },
                Some("PATH+") => return out,
                _ => {}
            }
            i += 1;
        }
        let Some(w) = words.get(i).filter(|w| !w.dynamic) else { return out };
        let name = if w.tilde { expand_path(&w.text, &path, home).unwrap_or_else(|| w.text.clone()) } else { w.text.clone() }; // fallback: a `~` word with nothing to fill in stays as written
        out.push((Next::Program(name.clone(), external), path.clone()));
        i += 1;
        let next = |i: usize| words.get(i).map(|w| w.text.as_str());
        match name.rsplit('/').next() {
            Some("env") => {
                external = true;
                while let Some(w) = words.get(i) {
                    let t = w.text.as_str();
                    if t == "-u" || t == "--unset" {
                        i += 2;
                    } else if t.starts_with("--unset=") {
                        i += 1;
                    } else if t == "--" {
                        i += 1;
                        break;
                    } else if t.starts_with('-') {
                        return out; // an option that changes the folder or the environment
                    } else if t.contains('=') {
                        if w.bare_path {
                            out.push((Next::SplitArgument, path.clone()));
                        }
                        if let Some(v) = t.strip_prefix("PATH=") {
                            match expand_path(v, &path, home) {
                                Some(p) => path = p,
                                None => return out,
                            }
                        }
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            Some("nice") => {
                external = true;
                match next(i) {
                    Some("-n" | "--adjustment") => i += 2,
                    Some(t) if t.starts_with("-n") || t.starts_with("--adjustment=") || (t.len() > 1 && t.starts_with('-') && t[1..].chars().all(|c| c.is_ascii_digit())) => i += 1,
                    Some(t) if t.starts_with('-') => return out,
                    _ => {}
                }
            }
            Some("time") => {
                while next(i) == Some("-p") {
                    i += 1;
                }
                if next(i).is_some_and(|t| t.starts_with('-')) {
                    return out;
                }
            }
            Some("pixi") if next(i) == Some("run") => {
                out.push((Next::PixiRun(words[i + 1..].to_vec()), path.clone()));
                return out;
            }
            _ => return out,
        }
    }
}

/// The options of `pixi run` before its command: (manifest, environment, the command's first word). None when they cannot
/// be read, or `--clean-env` drops the PATH.
fn pixi_args(words: &[Word]) -> Option<(Option<String>, Option<String>, &Word)> {
    let (mut manifest, mut env, mut i) = (None, None, 0);
    while let Some(w) = words.get(i) {
        let t = w.text.as_str();
        let take = |i: &mut usize| {
            *i += 1;
            words.get(*i).filter(|w| !w.dynamic).map(|w| w.text.clone())
        };
        match t {
            "--manifest-path" | "-m" => manifest = Some(take(&mut i)?),
            "-e" | "--environment" => env = Some(take(&mut i)?),
            "--locked" | "--frozen" | "--as-is" | "--no-install" | "--no-progress" | "--no-config" | "-q" | "-v" => {}
            "--" => return words.get(i + 1).map(|w| (manifest, env, w)),
            _ if t.starts_with("--manifest-path=") || t.starts_with("--environment=") => {
                if w.dynamic {
                    return None;
                }
                let v = Some(w.value().to_string());
                if t.starts_with("--m") {
                    manifest = v;
                } else {
                    env = v;
                }
            }
            _ if t.starts_with('-') => return None,
            _ => return Some((manifest, env, w)),
        }
        i += 1;
    }
    None
}

/// Why `name` cannot be started on `path` in `cwd`, or None.
fn missing(name: &str, external: bool, path: &str, cwd: &Path) -> Result<Option<String>> {
    if name.contains('/') {
        let p = cwd.join(name);
        return Ok(match std::fs::metadata(&p) {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(format!("{name}: no such file")), // fallback: not there is the answer looked for
            Err(e) => return Err(Error::io("look at", &p, e)),
            Ok(m) if m.is_dir() => Some(format!("{name}: a folder, not a program")),
            Ok(_) if rustix::fs::access(&p, rustix::fs::Access::EXEC_OK).is_err() => Some(format!("{name}: not executable")), // fallback: a file that cannot be run is the answer looked for
            Ok(_) => None,
        });
    }
    // bash itself answers, so builtins, keywords and exported functions count as the job's shell would count them
    let ask = if external { "type -P -- \"$1\"" } else { "command -v -- \"$1\"" };
    let status = Command::new("/bin/bash")
        .args(["-c", ask, "bash", name])
        .env("PATH", path)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .map_err(|e| Error::Other(format!("job run: cannot start /bin/bash to look for {name}: {e}")))?;
    Ok((!status.success()).then(|| not_found(name, path)))
}

fn not_found(name: &str, path: &str) -> String {
    format!("{name} not found on the job's PATH (PATH={}, first 3 entries)", path.split(':').take(3).collect::<Vec<_>>().join(":"))
}

/// The entry of `path` with a space whose second half `word` starts with, or with `word` None any entry with a space.
fn spaced_entry<'a>(path: &'a str, word: Option<&str>) -> Option<&'a str> {
    path.split(':').find(|e| e.split(' ').skip(1).any(|half| word.is_none_or(|w| half.contains('/') && w.starts_with(half))))
}

fn split_note(entry: &str) -> String {
    format!("the PATH entry \"{entry}\" has a space, which splits an unquoted env PATH=...: quote it, as env \"PATH=$PATH\"")
}

/// Run `pixi` read-only for the job: its stdout as JSON. None, noted on stderr and logged, when pixi cannot answer: the
/// job's own `pixi run` then tells.
fn pixi_json(args: &[&str], manifest: Option<&str>, env: Option<&str>, path: &str, cwd: &Path) -> Option<Value> {
    let found = match crate::core::testrun::program_on("pixi", Some(path.as_ref())) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("job run: the command after `pixi run` was not checked: {e}");
            // fallback: an environment pixi cannot describe is left to the job's own `pixi run`
            crate::core::fallback::used("pixi program check", e, "not checked");
            return None;
        }
    };
    let mut c = Command::new(found);
    c.args(args);
    if let Some(m) = manifest {
        c.args(["--manifest-path", m]);
    }
    if let Some(e) = env {
        c.args(["-e", e]);
    }
    let why = match c.env("PATH", path).current_dir(cwd).stdin(Stdio::null()).output() {
        Ok(o) if o.status.success() => match serde_json::from_slice(&o.stdout) {
            Ok(v) => return Some(v),
            Err(e) => format!("its answer is not JSON: {e}"),
        },
        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
        Err(e) => e.to_string(),
    };
    eprintln!("job run: the command after `pixi run` was not checked: pixi {}: {why}", args.join(" "));
    // fallback: an environment pixi cannot describe is left to the job's own `pixi run`
    crate::core::fallback::used("pixi program check", why, "not checked");
    None
}

/// The first word of `pixi run`, looked up on the environment's PATH; a task of the manifest passes.
fn pixi_missing(words: &[Word], path: &str, cwd: &Path) -> Result<Option<String>> {
    let Some((manifest, env, word)) = pixi_args(words) else { return Ok(None) };
    if word.dynamic || word.assigns.is_some() {
        return Ok(None);
    }
    let (manifest, env) = (manifest.as_deref(), env.as_deref());
    let Some(hook) = pixi_json(&["shell-hook", "--as-is", "--json"], manifest, env, path, cwd) else { return Ok(None) };
    let Some(inside) = hook["environment_variables"]["PATH"].as_str() else {
        return Err(Error::Other("job run: `pixi shell-hook --json` gave no PATH".into()));
    };
    // an environment that is not installed yet has no folder; `pixi run` installs it, so nothing can be told now
    if !inside.split(':').next().is_some_and(|first| Path::new(first).is_dir()) {
        return Ok(None);
    }
    let Some(why) = missing(&word.text, false, inside, cwd)? else { return Ok(None) };
    let Some(list) = pixi_json(&["task", "list", "--json"], manifest, None, path, cwd) else { return Ok(None) };
    Ok((!has_task(&list, &word.text)).then_some(why))
}

/// Whether the answer of `pixi task list --json` names the task, in any environment or feature.
fn has_task(v: &Value, name: &str) -> bool {
    match v {
        Value::Array(a) => a.iter().any(|x| has_task(x, name)),
        Value::Object(o) => o.get("tasks").and_then(Value::as_array).is_some_and(|a| a.iter().any(|t| t["name"] == name)) || o.values().any(|x| has_task(x, name)),
        _ => false,
    }
}

/// Why `job run` must refuse the shell text `cmd`, run in `cwd` with the PATH `path`; None to accept it. `built_later` (the
/// run waits for another job) lets a program given by path be missing, since that job may make it.
pub fn refusal(cmd: &str, path: &str, cwd: &Path, home: &Path, built_later: bool) -> Result<Option<String>> {
    for (next, on) in walk(&first_words(cmd), path, home) {
        match next {
            Next::Program(name, external) => {
                if built_later && name.contains('/') {
                    continue;
                }
                if let Some(why) = missing(&name, external, &on, cwd)? {
                    return Ok(Some(match spaced_entry(path, Some(&name)) {
                        Some(e) => format!("{why}; {}", split_note(e)),
                        None => why,
                    }));
                }
            }
            Next::SplitArgument => {
                if let Some(e) = spaced_entry(path, None) {
                    return Ok(Some(split_note(e)));
                }
            }
            Next::PixiRun(words) => return pixi_missing(&words, &on, cwd),
        }
    }
    Ok(None)
}

/// A file a command names: the word as given and the file in `cwd`.
#[derive(Debug, Clone, PartialEq)]
pub struct Script {
    pub given: String,
    pub path: std::path::PathBuf,
}

/// `python3.12` is `python`'s interpreter; `python_prep.py` is not.
fn is_python(base: &str) -> bool {
    base.strip_prefix("python").is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_shell(base: &str) -> bool {
    matches!(base, "bash" | "sh" | "zsh" | "dash")
}

fn is_interpreter(base: &str) -> bool {
    is_shell(base) || is_python(base) || matches!(base, "julia" | "Rscript" | "node" | "perl" | "ruby")
}

fn base(w: &Word) -> &str {
    w.text.rsplit('/').next().expect("a split has a part")
}

/// What a simple command runs.
enum Runs {
    /// This file of the project: an interpreter's script, its `-m` module, or a program given by path.
    File(Script),
    /// Its program's text is in the command (`-c`, `-e`), or what stands where the script would cannot be told (`python $X`,
    /// `env -C`).
    Opaque,
    Nothing,
}

/// What the interpreter `name` runs, given the words after it. `file` finds a word among the project's files.
fn interpreted(name: &str, rest: &[Word], file: &dyn Fn(&str) -> Option<Script>) -> Runs {
    let mut k = 0;
    while let Some(w) = rest.get(k) {
        let t = w.text.as_str();
        if w.dynamic {
            return Runs::Opaque;
        }
        match t.strip_prefix('-').filter(|f| !f.starts_with('-')) {
            Some(flags) if is_shell(name) => {
                if flags.contains('c') {
                    return Runs::Opaque;
                }
                k += usize::from(flags.ends_with(['o', 'O']));
            }
            Some(flags) if is_python(name) => {
                if let Some(at) = flags.find(['c', 'm', 'W', 'X']) {
                    let (flag, tail) = flags[at..].split_at(1);
                    match flag {
                        "c" => return Runs::Opaque,
                        "m" => {
                            let module = if tail.is_empty() { rest.get(k + 1) } else { None };
                            if module.is_some_and(|m| m.dynamic) {
                                return Runs::Opaque;
                            }
                            let module = module.map_or(tail, |m| m.text.as_str()).replace('.', "/"); // fallback: `-mNAME` holds the name itself
                            let found = file(&format!("{module}.py")).or_else(|| file(&format!("{module}/__main__.py")));
                            // fallback: a module with no file in the project leaves the first file named as the script
                            return found.map_or(Runs::Nothing, Runs::File);
                        }
                        _ => k += usize::from(tail.is_empty()),
                    }
                }
            }
            Some(flags) if flags.starts_with(['e', 'E']) => return Runs::Opaque,
            Some(_) => {}
            None if t == "--eval" || t == "--print" => return Runs::Opaque,
            None if !t.starts_with('-') => {
                if let Some(s) = file(t) {
                    return Runs::File(s);
                }
            }
            None => {}
        }
        k += 1;
    }
    Runs::Nothing
}

/// What the simple command `words` runs: the first interpreter's script, or the program of the project given by path.
fn run_by(words: &[Word], file: &dyn Fn(&str) -> Option<Script>) -> Runs {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |s: &Script| s.path.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
    for (i, w) in words.iter().enumerate() {
        let name = base(w);
        if name == "env" {
            let mut options = words[i + 1..].iter().take_while(|w| w.text.starts_with('-') || w.assigns.is_some());
            if options.any(|o| ["-C", "--chdir", "-S", "--split-string"].iter().any(|x| o.text.starts_with(x))) {
                return Runs::Opaque;
            }
        } else if is_interpreter(name) {
            return interpreted(name, &words[i + 1..], file);
        } else if w.assigns.is_none() && !w.dynamic && !w.text.starts_with('-') && w.text.contains('/') {
            if let Some(s) = file(&w.text).filter(|s| runnable(s)) {
                return Runs::File(s);
            }
        }
    }
    Runs::Nothing
}

/// The files of the folder `inside` that the commands of the shell text name, the run's script first: what the first
/// interpreter or program of the project runs, else the first file named. Interpreters and wrappers are never one. A `cd`
/// moves the folder the later words start from. None: no file is named, or the program's text is in the command
/// (`bash -c`) before any script.
pub fn tied(cmd: &str, cwd: &Path, inside: &Path) -> Option<Vec<Script>> {
    let mut cwd = cwd.to_path_buf();
    let mut out: Vec<Script> = Vec::new();
    let mut script: Option<Script> = None;
    let mut opaque = false;
    let add = |out: &mut Vec<Script>, s: Script| {
        if !out.iter().any(|x| x.path == s.path) {
            out.push(s);
        }
    };
    for words in commands(cmd) {
        if words.first().is_some_and(|w| w.text == "cd") {
            match words.get(1).filter(|w| !w.dynamic) {
                Some(to) => cwd = cwd.join(&to.text),
                None => opaque = true,
            }
            continue;
        }
        let file = |given: &str| {
            let path = cwd.join(given);
            // fallback: a word that resolves to nothing names no file
            (path.is_file() && path.canonicalize().is_ok_and(|p| p.starts_with(inside))).then(|| Script { given: given.to_string(), path })
        };
        match run_by(&words, &file) {
            Runs::File(s) => {
                add(&mut out, s.clone());
                if script.is_none() && !opaque {
                    script = Some(s);
                }
            }
            Runs::Opaque => opaque = true,
            Runs::Nothing => {}
        }
        let program = words.iter().position(|w| w.assigns.is_none());
        for (i, w) in words.iter().enumerate() {
            let name = base(w);
            let wrapper = matches!(name, "env" | "nice" | "time" | "timeout" | "nohup" | "setsid" | "stdbuf" | "ionice" | "taskset" | "pixi");
            // a bare first word runs from PATH, not from the folder
            if w.dynamic || wrapper || is_interpreter(name) || (Some(i) == program && !w.text.contains('/')) {
                continue;
            }
            // `run.mac`, `--config=run.mac`, `CFG=run.mac`
            for given in std::iter::once(w.text.as_str()).chain(w.text.split_once('=').map(|(_, v)| v)) {
                if let Some(s) = file(given) {
                    add(&mut out, s);
                }
            }
        }
    }
    match script {
        Some(s) => {
            out.retain(|x| x.path != s.path);
            out.insert(0, s);
        }
        None if opaque => return None,
        None => {}
    }
    (!out.is_empty()).then_some(out)
}

/// What can be checked of an `--on` command on the machine.
#[derive(Debug, Clone, PartialEq)]
pub enum Remote {
    /// A bare name, looked up in the pixi environment `env` and the machine's PATH.
    Name { name: String, env: String },
    /// An absolute path.
    Path(String),
}

/// The program of an `--on` command (`words` as given to `job run`; the machine runs them after `pixi run`).
pub fn remote_program(words: &[String]) -> Option<Remote> {
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.+-/".contains(c));
    let mut env = "default".to_string();
    let parsed: Vec<Word> = if words.len() == 1 {
        first_words(&words[0])
    } else {
        let given: Vec<Word> = words
            .iter()
            .map(|w| Word { text: w.clone(), dynamic: w.contains('$'), assigns: w.split_once('=').filter(|(n, _)| !n.is_empty() && n.chars().all(ident)).map(|(n, _)| n.to_string()), ..Word::default() })
            .collect();
        let (manifest, e, first) = pixi_args(&given)?;
        if manifest.is_some() {
            return None;
        }
        let at = given.iter().position(|w| std::ptr::eq(w, first))?;
        env = e.unwrap_or(env); // fallback: no `-e` is pixi's `default` environment
        given[at..].to_vec()
    };
    // a PATH of the command's own makes the machine's PATH no guide
    if parsed.iter().any(|w| w.text.starts_with("PATH=") || w.text.starts_with("PATH+=")) {
        return None;
    }
    // only the first program that is no wrapper: the wrappers are on every machine
    let last = walk(&parsed, "", Path::new("/nonexistent")).into_iter().rev().find_map(|(n, _)| match n {
        Next::Program(name, _) => Some(name),
        _ => None,
    })?;
    if !plain(&last) || !plain(&env) || matches!(last.as_str(), "env" | "nice" | "time" | "pixi") {
        return None;
    }
    if last.starts_with('/') {
        Some(Remote::Path(last))
    } else {
        (!last.contains('/')).then_some(Remote::Name { name: last, env })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_read_as_bash_reads_them() {
        // expected: the words bash makes of these texts
        let w = |s: &str| first_words(s).into_iter().map(|w| w.text).collect::<Vec<_>>();
        assert_eq!(w("A='x y' \"b c\" d\\ e; f"), ["A=x y", "b c", "d e"]);
        assert_eq!(w("cmd>out"), ["cmd"]);
        assert_eq!(w("# note"), Vec::<String>::new());
        assert_eq!(w("'open"), Vec::<String>::new());
        assert!(first_words("$(which x) a")[0].dynamic);
    }

    #[test]
    fn the_files_of_a_command_are_found_behind_wrappers_and_interpreters() {
        let d = crate::core::testutil::scratch("tied").canonicalize().unwrap();
        for f in ["a.py", "run.sh", "run.mac", "python_prep.py"] {
            std::fs::write(d.join(f), "").unwrap();
        }
        let s = |c: &str| tied(c, &d, &d).map(|s| s.into_iter().map(|s| s.given).collect::<Vec<_>>().join(" "));
        for c in ["python3 a.py", "python -u a.py --x 1", "env -u X A=1 nice -n 5 python a.py", "timeout -k 5 1500 pixi run -e gpu python a.py", "/usr/bin/env python a.py", "taskset -c 0 /usr/bin/python3 a.py", "mpirun -n 4 a.py", "A=1 stdbuf -oL python3.12 a.py > run.mac"] {
            assert_eq!(s(c).as_deref(), Some("a.py"), "{c}");
        }
        assert_eq!(s("bash run.sh a.py").as_deref(), Some("run.sh a.py"));
        assert_eq!(s("./run.sh --config=run.mac").as_deref(), Some("./run.sh run.mac"));
        assert_eq!(s("python python_prep.py").as_deref(), Some("python_prep.py"));
        assert_eq!(tied("python3 a.py", &d, &d.join("elsewhere")), None, "a file outside the project is no script");
        for c in ["bash -c 'python a.py'", "bash -lc x a.py", "python -c 'pass' a.py", "python $X a.py", "cd /x && python a.py", "python gone.py", "env -C /x python a.py", "run.sh", "python -m pytest", "python -c x && python a.py", "cd $X && python a.py"] {
            assert_eq!(s(c), None, "{c}");
        }
        for d2 in ["pkg/main", "sub"] {
            std::fs::create_dir_all(d.join(d2)).unwrap();
        }
        for f in ["pkg/mod.py", "pkg/main/__main__.py", "sub/b.py", "cfg.json", "pixi.toml", "in.txt", "out.txt"] {
            std::fs::write(d.join(f), "").unwrap();
        }
        // the first file is the script: what the interpreter runs
        for (c, files) in [
            ("CFG=cfg.json python3 a.py", "a.py cfg.json"),
            ("pixi run --manifest-path pixi.toml python a.py", "a.py pixi.toml"),
            ("python3 -W error -u a.py cfg.json", "a.py cfg.json"),
            ("python -m pkg.mod cfg.json", "pkg/mod.py cfg.json"),
            ("python -um pkg.main", "pkg/main/__main__.py"),
            // no module file under the folder: the first file named
            ("python -m pytest a.py", "a.py"),
            // every command of a shell line, and a file read by `<`; a file written by `>` is not tied
            ("python3 a.py && ./run.sh; cat < in.txt | python3 pkg/mod.py > out.txt 2>&1", "a.py run.sh in.txt pkg/mod.py"),
            ("mkdir -p x && python3 a.py\npython3 -c 'pass' cfg.json", "a.py cfg.json"),
            ("cd sub && python3 b.py", "b.py"),
        ] {
            let got = s(c);
            let got = got.as_deref().map(|g| g.replace("./", ""));
            assert_eq!(got.as_deref(), Some(files), "{c}");
        }
    }

    #[test]
    fn what_an_on_command_lets_the_machine_check() {
        let p = |w: &[&str]| remote_program(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let name = |n: &str, e: &str| Some(Remote::Name { name: n.into(), env: e.into() });
        assert_eq!(p(&["python", "a.py"]), name("python", "default"));
        assert_eq!(p(&["-e", "gpu", "env", "A=1", "python"]), name("python", "gpu"));
        assert_eq!(p(&["cd /x && ./a"]), name("cd", "default"));
        assert_eq!(p(&["/opt/x/run", "1"]), Some(Remote::Path("/opt/x/run".into())));
        for unchecked in [&["$JOB_CODE/a.sh", "1"][..], &["./a.sh", "1"], &["PATH=/x:$PATH y"], &["$X y"]] {
            assert_eq!(p(unchecked), None, "{unchecked:?}");
        }
    }
}
