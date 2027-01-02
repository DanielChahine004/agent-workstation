//! The signed-in `gh` CLI, read-only: one GraphQL `query` (never a mutation), REST GETs, and `run view --log-failed` (job.py
//! `gh_graphql`, `gh_rest_get`, `_gh_read`). Tests inject a fake `GhApi`; nothing in a test starts `gh`.

use super::exec::{capture, Failed};
use super::jv::{last_line, truthy};
use regex::Regex;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

pub const TIMEOUT_S: f64 = 30.0;

pub trait GhApi: Send + Sync {
    /// The `data` of one GraphQL query. Err: the reason, in one line.
    fn graphql(&self, query: &str) -> Result<Value, String>;
    /// The JSON list one REST GET of `repos/OWNER/REPO/pulls/N/files?per_page=100&page=P` answers.
    fn rest_list(&self, path: &str) -> Result<Value, String>;
    /// One read-only `gh` call (`api -X GET ...` or `run view ...`): its stdout.
    fn read(&self, args: &[String]) -> Result<String, String>;
}

pub struct GhCli;

fn exe() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let p = d.join("gh");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    // the pixi install of gh: the same second place Python looks
    match std::env::var_os("HOME") {
        Some(h) => Ok(PathBuf::from(h).join(".pixi/bin/gh")),
        None => Err("cannot run gh: HOME is not set".into()),
    }
}

/// (exit code, stdout, stderr)
type Out3 = (Option<i32>, Vec<u8>, Vec<u8>);

fn run(args: &[String]) -> Result<Out3, String> {
    let mut c = Command::new(crate::core::testrun::program(exe()?)?);
    c.args(args).env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1");
    match capture(&mut c, TIMEOUT_S) {
        Ok(d) => Ok((d.code, d.stdout, d.stderr)),
        Err(Failed::TimedOut) => Err("gh timed out".into()),
        Err(Failed::Spawn(m)) => Err(format!("cannot run gh: {m}")),
        Err(Failed::Io(m)) => Err(format!("gh: {m}")),
    }
}

fn path_re() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"^repos/[\w.-]+/[\w.-]+/pulls/\d+/files\?per_page=100&page=\d$").expect("static regex"))
}

impl GhApi for GhCli {
    fn graphql(&self, query: &str) -> Result<Value, String> {
        let (_, out, err) = run(&["api".into(), "graphql".into(), "-f".into(), format!("query={query}")])?;
        match serde_json::from_slice::<Value>(&out) {
            Ok(d) if truthy(&d["data"]) => return Ok(d["data"].clone()),
            Ok(_) => {}
            Err(e) => eprintln!("gh api graphql: the answer is not JSON: {e}"),
        }
        Err(last_line(&String::from_utf8_lossy(&err), "gh api graphql failed", 160))
    }

    fn rest_list(&self, path: &str) -> Result<Value, String> {
        if !path_re().is_match(path) {
            return Err("refusing an unexpected GitHub path".into());
        }
        let (_, out, err) = run(&["api".into(), "-X".into(), "GET".into(), path.into()])?;
        match serde_json::from_slice::<Value>(&out) {
            Ok(v) if v.is_array() => Ok(v),
            _ => Err(last_line(&String::from_utf8_lossy(&err), "gh api failed", 160)),
        }
    }

    fn read(&self, args: &[String]) -> Result<String, String> {
        let (code, out, err) = run(args)?;
        if code != Some(0) {
            let what = match code {
                Some(c) => format!("gh exit {c}"),
                None => "gh ended by a signal".to_string(),
            };
            return Err(last_line(&String::from_utf8_lossy(&err), &what, 160));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}
