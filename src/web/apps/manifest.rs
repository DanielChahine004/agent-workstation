//! `app.toml`: what an app folder declares (spec plan/specs/apps_core.md, item 3). Unknown keys, wrong types and paths outside
//! the folder are errors that name the key; the tile then shows the error and the app does nothing else.

use std::path::{Component, Path, PathBuf};

/// Every key `app.toml` may hold.
pub const KEYS: [&str; 11] = ["name", "icon", "group", "note", "page", "url", "command", "run", "api", "inject", "service_worker"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// Running while a view mark is under 30 s old (the app's page shown, or a request to it).
    WhileOpen,
    /// Running whenever the server runs.
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Manifest {
    pub name: Option<String>,
    pub icon: Option<String>,
    pub group: Option<String>,
    pub note: Option<String>,
    pub page: Option<String>,
    pub url: Option<String>,
    /// The words of the command, run as an argument list (never through a shell); see `parse_command`.
    pub command: Option<Vec<String>>,
    pub run: Option<RunMode>,
    /// The command listens on the port the core picks (`$PORT`), and `/apps/<name>/api/*` reaches it.
    pub api: bool,
    pub inject: Option<String>,
    pub service_worker: Option<String>,
}

impl Manifest {
    /// Does the app do anything besides show a tile (a command, a proxied port, an injected script, a service worker)?
    pub fn is_addon(&self) -> bool {
        self.command.is_some() || self.api || self.inject.is_some() || self.service_worker.is_some()
    }

    /// The parts it declares, in a fixed order, for `job app ls`.
    pub fn parts(&self) -> Vec<&'static str> {
        let mut v = vec![];
        for (on, n) in [(self.page.is_some(), "page"), (self.url.is_some(), "url"), (self.command.is_some(), "command"), (self.api, "api"), (self.inject.is_some(), "inject"), (self.service_worker.is_some(), "service_worker")] {
            if on {
                v.push(n);
            }
        }
        v
    }
}

/// An app name: lower-case letters, digits and single hyphens (the address `/apps/<name>/`).
pub fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.split('-').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

fn text(t: &toml::Table, k: &str) -> Result<Option<String>, String> {
    match t.get(k) {
        None => Ok(None),
        Some(toml::Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(v) => Err(format!("app.toml: `{k}` must be non-empty text, got {v}")),
    }
}

/// Programs a command may start with, if the next word is a file of the app's folder.
pub const INTERPRETERS: [&str; 5] = ["python3", "python", "node", "bash", "sh"];

/// A word of a command: no `/` or `~` first, no `..` path part, and only plain ASCII from `A-Za-z0-9._/=,+@%-` (no expansion, no chaining, no invisible characters).
fn word_ok(w: &str) -> Result<(), String> {
    if w.is_empty() || w.chars().any(char::is_whitespace) {
        return Err(format!("`{w}` is empty or holds a space (a word of the command has none, also none at its ends)"));
    }
    if w.starts_with('/') || w.starts_with('~') {
        return Err(format!("`{w}` starts with / or ~ (a command names files of its own folder)"));
    }
    if w.split('/').any(|p| p == "..") {
        return Err(format!("`{w}` climbs out of the app folder (no `..`)"));
    }
    // only plain ASCII: an invisible or look-alike character (U+200B, U+202E, an accent) would make the printed command lie
    if let Some(c) = w.chars().find(|c| !(c.is_ascii_alphanumeric() || "._/=,+@%-".contains(*c))) {
        return Err(format!("`{w}` holds `{}`: a command word is plain ASCII from A-Z a-z 0-9 . _ / = , + @ % - (no shell syntax, no URL, no invisible characters)", c.escape_default()));
    }
    Ok(())
}

/// `command`: a string (split on spaces) or an array of strings, run as an argument list. Either the first word is a file of the app's
/// folder, or it is an interpreter of `INTERPRETERS` and the second word is such a file. Nothing goes through `sh -c`, so the consent
/// (a hash of the folder) covers the code the command starts.
pub fn parse_command(dir: &Path, v: Option<&toml::Value>) -> Result<Option<Vec<String>>, String> {
    let words: Vec<String> = match v {
        None => return Ok(None),
        Some(toml::Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
        Some(toml::Value::Array(a)) => a.iter().map(|x| x.as_str().map(str::to_string).ok_or_else(|| format!("app.toml: `command` array holds {x}, not text"))).collect::<Result<_, _>>()?,
        Some(other) => return Err(format!("app.toml: `command` must be text or a list of text, got {other}")),
    };
    if words.is_empty() {
        return Err("app.toml: `command` is empty".into());
    }
    for w in &words {
        word_ok(w).map_err(|e| format!("app.toml: `command`: {e}"))?;
    }
    let target = if INTERPRETERS.contains(&words[0].as_str()) {
        words.get(1).ok_or_else(|| format!("app.toml: `command` starts with {} and needs a file of the app folder next", words[0]))?
    } else {
        &words[0]
    };
    if target.starts_with('-') {
        return Err(format!("app.toml: `command`: `{target}` starts with `-`: an option, not a file of the app folder (write ./{target})"));
    }
    let root = dir.canonicalize().map_err(|e| format!("app.toml: cannot read the app folder {}: {e}", dir.display()))?;
    let full = root.join(target).canonicalize().map_err(|e| format!("app.toml: `command`: `{target}` is not a file of the app folder ({e}); a command is a file of the folder, or an interpreter ({}) and a file", INTERPRETERS.join(", ")))?;
    if !full.starts_with(&root) || !full.is_file() {
        return Err(format!("app.toml: `command`: `{target}` is not a file inside the app folder"));
    }
    Ok(Some(words))
}

/// The program and arguments to start: an interpreter as named (through `/usr/bin/env` for systemd, which wants a path), else the folder's file by full path.
pub fn argv(dir: &Path, words: &[String], via_env: bool) -> Vec<String> {
    if INTERPRETERS.contains(&words[0].as_str()) {
        let mut v = if via_env { vec!["/usr/bin/env".to_string()] } else { vec![] };
        v.extend(words.iter().cloned());
        v
    } else {
        let mut v = vec![dir.join(&words[0]).display().to_string()];
        v.extend(words[1..].iter().cloned());
        v
    }
}

/// The file `rel` names inside `dir`: relative, no `..`, and (after links are followed) still inside `dir`, and a file.
pub fn file_in(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("`{rel}` must be a path inside the app folder (no `..`, not absolute)"));
    }
    if p.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return Err(format!("`{rel}` has a dot name: files an app serves or loads have none (a dot name holds state, never code the dashboard runs)"));
    }
    let root = dir.canonicalize().map_err(|e| format!("cannot read the app folder {}: {e}", dir.display()))?;
    let full = root.join(p).canonicalize().map_err(|e| format!("`{rel}`: {e}"))?;
    if !full.starts_with(&root) {
        return Err(format!("`{rel}` leads outside the app folder"));
    }
    if !full.is_file() {
        return Err(format!("`{rel}` is not a file"));
    }
    Ok(full)
}

/// Read and check `dir/app.toml`.
pub fn load(dir: &Path) -> Result<Manifest, String> {
    let f = dir.join("app.toml");
    let body = match std::fs::read_to_string(&f) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("app.toml is missing".into()),
        Err(e) => return Err(format!("cannot read app.toml: {e}")),
    };
    parse(dir, &body)
}

pub fn parse(dir: &Path, body: &str) -> Result<Manifest, String> {
    let t = body.parse::<toml::Table>().map_err(|e| format!("app.toml: {}", e.to_string().trim_end().replace('\n', " ")))?;
    if t.contains_key("port") {
        return Err("app.toml: `port` is not a key any more: the core picks the port and gives it to the command in $PORT; write `api = true` to reach the command through /apps/<name>/api/".into());
    }
    if let Some(k) = t.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!("app.toml: unknown key `{k}` (allowed: {})", KEYS.join(", ")));
    }
    let mut m = Manifest { name: text(&t, "name")?, icon: text(&t, "icon")?, group: text(&t, "group")?, note: text(&t, "note")?, page: text(&t, "page")?, url: text(&t, "url")?, command: parse_command(dir, t.get("command"))?, inject: text(&t, "inject")?, service_worker: text(&t, "service_worker")?, ..Manifest::default() };
    m.run = match text(&t, "run")?.as_deref() {
        None => None,
        Some("while-open") => Some(RunMode::WhileOpen),
        Some("always") => Some(RunMode::Always),
        Some(other) => return Err(format!("app.toml: `run` must be \"while-open\" or \"always\", got {other:?}")),
    };
    m.api = match t.get("api") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(v) => return Err(format!("app.toml: `api` must be true or false, got {v}")),
    };
    if m.api && m.command.is_none() {
        return Err("app.toml: `api = true` needs a `command` (the core picks the port the command listens on)".into());
    }
    if m.page.is_some() && m.url.is_some() {
        return Err("app.toml: `page` and `url` cannot both be set (a page, or a link tile)".into());
    }
    if let Some(u) = &m.url {
        if !u.starts_with("https://") {
            return Err(format!("app.toml: `url` must start with https://, got {u:?}"));
        }
    }
    match (&m.command, m.run) {
        (Some(_), None) => return Err("app.toml: `command` needs `run = \"while-open\"` or `run = \"always\"`".into()),
        (None, Some(_)) => return Err("app.toml: `run` needs a `command`".into()),
        _ => {}
    }
    for (k, v) in [("inject", &m.inject), ("service_worker", &m.service_worker)] {
        // these two run in the dashboard's own origin (no sandbox): only a script, never a document
        if let Some(rel) = v.as_deref().filter(|r| !(r.ends_with(".js") || r.ends_with(".mjs"))) {
            return Err(format!("app.toml: `{k}` must be a .js file, got `{rel}`"));
        }
    }
    for (k, v) in [("page", &m.page), ("inject", &m.inject), ("service_worker", &m.service_worker)] {
        if let Some(rel) = v {
            file_in(dir, rel).map_err(|e| format!("app.toml: `{k}`: {e}"))?;
        }
    }
    if m.parts().is_empty() {
        return Err("app.toml declares no page, url, command, api, inject or service_worker".into());
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jobrs-manifest-{}", std::process::id())).join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), "<p>x</p>").unwrap();
        std::fs::write(d.join("inject.js"), "1").unwrap();
        d
    }

    #[test]
    fn names() {
        for ok in ["a", "voice", "my-app-2"] {
            assert!(name_ok(ok), "{ok}");
        }
        for bad in ["", "A", "a b", "-a", "a-", "a--b", "a/b", "..", "a.b"] {
            assert!(!name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_full_manifest() {
        let d = dir("full");
        let m = parse(&d, "name='Demo'\nicon='doc'\ngroup='G'\nnote='n'\npage='index.html'\ncommand='index.html'\nrun='while-open'\napi=true\ninject='inject.js'\n").unwrap();
        assert_eq!((m.name.as_deref(), m.run, m.api, m.inject.as_deref()), (Some("Demo"), Some(RunMode::WhileOpen), true, Some("inject.js")));
        assert!(m.is_addon());
        assert_eq!(m.parts(), ["page", "command", "api", "inject"]);
    }

    #[test]
    fn each_error_names_its_cause() {
        let d = dir("bad");
        let err = |t: &str| parse(&d, t).unwrap_err();
        assert!(err("bogus = 1").contains("unknown key `bogus`"));
        assert!(err("page = 3").contains("`page` must be non-empty text"));
        assert!(err("page = 'index.html'\nurl = 'https://x.y'").contains("cannot both be set"));
        assert!(err("url = 'http://x.y'").contains("must start with https://"));
        assert!(err("command = 'index.html'").contains("needs `run"));
        assert!(err("command = 'cd ..; sh x'\nrun='always'").contains("climbs") || err("command = 'cd ..; sh x'\nrun='always'").contains("shell syntax"));
        assert!(err("command = 'sh $HOME/x.sh'\nrun='always'").contains("shell syntax"));
        assert!(err("command = '/bin/sh x'\nrun='always'").contains("starts with /"));
        assert!(err("command = 'curl index.html'\nrun='always'").contains("not a file of the app folder"));
        assert!(err("command = 'sh'\nrun='always'").contains("needs a file"));
        assert!(err("run = 'always'").contains("needs a `command`"));
        assert!(err("command = 'index.html'\nrun = 'sometimes'").contains("while-open"));
        assert!(parse(&d, "command = ['sh', 'index.html']\nrun = 'always'").is_ok());
        assert!(err("page = 'index.html'\nport = 8123").contains("the core picks the port"));
        assert!(err("api = 3").contains("true or false"));
        assert!(err("page = 'index.html'\napi = true").contains("needs a `command`"));
        assert!(err("name = 'x'").contains("declares no page"), "a name alone declares nothing");
        assert!(err("inject = 'index.html'").contains("must be a .js file"));
        assert!(err("page = '../x.html'").contains("no `..`"));
        assert!(err("page = '/etc/passwd'").contains("no `..`"));
        assert!(err("page = 'missing.html'").contains("`page`"));
        assert!(err("").contains("declares no page"));
        assert!(err("page = 'index.html'\n[x]\n").contains("unknown key `x`"));
        assert!(err("page = ").contains("app.toml:"));
    }

    #[test]
    fn a_link_out_of_the_folder_is_refused() {
        let d = dir("link");
        let outside = d.parent().unwrap().join("outside.html");
        std::fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, d.join("evil.html")).unwrap();
        assert!(parse(&d, "page = 'evil.html'").unwrap_err().contains("outside the app folder"));
    }
}
