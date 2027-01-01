//! What every command needs: config, state, the back-end, and the way a command ends.

use crate::core::config::{config_path, Config};
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, State};
use crate::core::Error;
use crate::run::backend::LaunchError;
use crate::run::launch::slice_for;
use crate::run::backend::Backend;
use crate::run::choose::{self, Choice, Kind};
use crate::run::posix::Posix;
use crate::run::systemd::Systemd;
use std::path::PathBuf;
use std::sync::OnceLock;

/// How a command ends other than by returning an exit code.
#[derive(Debug)]
pub enum Fail {
    /// Python's `sys.exit("text")`: the text on stderr, exit 1.
    Msg(String),
    /// Exit with this code, nothing more to print.
    Code(i32),
    /// A step failed; stderr says `job: <cause>`, exit 1.
    Core(Error),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Core(e)
    }
}

impl From<LaunchError> for Fail {
    fn from(e: LaunchError) -> Self {
        Fail::Msg(format!("job run: {e}"))
    }
}

pub type Res<T> = Result<T, Fail>;

/// The text of a failure, as the command line would print it after `job: `.
pub fn describe(f: &Fail) -> String {
    match f {
        Fail::Msg(m) => m.clone(),
        Fail::Core(e) => e.to_string(),
        Fail::Code(c) => format!("exit code {c}"),
    }
}

/// Test runs (`JOBRS_TEST_UNITS` set): units are named `jobrs-test-<id>`, live in `jobrs-test.slice` outside `jobs.slice`, and
/// get `MemoryMax=256M`. This keeps a test of the Rust tool from touching Python's live units on a shared PC.
pub const TEST_ENV: &str = "JOBRS_TEST_UNITS";
pub const TEST_PREFIX: &str = "jobrs-test-";
pub const TEST_SLICE: &str = "jobrs-test.slice";
pub const TEST_JOBS_SLICE: &str = "jobrs.slice";
pub const TEST_MEMORY: &str = "256M";
/// Test runs only: unit names of one test's own. Job ids are unique within one state folder, unit names across the user's manager.
pub const TEST_PREFIX_ENV: &str = "JOBRS_TEST_UNIT_PREFIX";

/// The unit prefix of a test run: `$JOBRS_TEST_UNIT_PREFIX`, else [`TEST_PREFIX`]. It must stay inside `jobrs-test-`.
pub fn test_prefix() -> Res<String> {
    let p = crate::core::config::real_env(TEST_PREFIX_ENV).filter(|p| !p.is_empty()).unwrap_or_else(|| TEST_PREFIX.to_string()); // fallback: no own prefix means the shared test prefix
    if p.starts_with(TEST_PREFIX) && p.ends_with('-') {
        Ok(p)
    } else {
        Err(Fail::Msg(format!("{TEST_PREFIX_ENV} must start with {TEST_PREFIX:?} and end with '-', not {p:?}")))
    }
}

pub struct Ctx {
    pub cfg: Config,
    pub state: State,
    pub home: PathBuf,
    pub test_units: bool,
    /// A server starts without proving that systemd answers (a machine, or a test sandbox, without it still shows the page);
    /// a step that needs a unit then fails with systemd's own error.
    skip_support_check: bool,
    be: OnceLock<(Choice, Box<dyn Backend + Send + Sync>)>,
}

impl Ctx {
    pub fn load() -> Res<Ctx> {
        let cfg = Config::load()?;
        // a state folder written by a newer format than this binary reads stops every command, naming the version to use
        crate::core::versions::check_format(&cfg.state_dir, crate::core::versions::STATE_FORMAT)?;
        let state = cfg.state();
        let home = std::env::var("HOME").map(PathBuf::from).map_err(|_| Error::Config("HOME is not set".into()))?;
        let test_units = std::env::var(TEST_ENV).is_ok_and(|v| !v.is_empty());
        Ok(Ctx { cfg, state, home, test_units, skip_support_check: false, be: OnceLock::new() })
    }

    /// A context from a config already built (tests and tools that choose every path themselves).
    pub fn with_config(cfg: Config, home: PathBuf) -> Ctx {
        let state = cfg.state();
        Ctx { cfg, state, home, test_units: false, skip_support_check: true, be: OnceLock::new() }
    }

    /// The same context, with the up-front systemd check left out of [`Ctx::be`].
    pub fn without_support_check(mut self) -> Ctx {
        self.skip_support_check = true;
        self
    }

    /// The back-end. The first call chooses it (design section 5) and, for `Systemd`, checks that this machine can run it and
    /// stops with the missing item named.
    pub fn be(&self) -> Res<&(dyn Backend + Send + Sync)> {
        Ok(&*self.be_choice()?.1)
    }

    /// The choice of back-end and its reason, for the first line of `job serve` and `job memguard`.
    pub fn choice(&self) -> Res<&Choice> {
        Ok(&self.be_choice()?.0)
    }

    fn be_choice(&self) -> Res<&(Choice, Box<dyn Backend + Send + Sync>)> {
        if let Some(b) = self.be.get() {
            return Ok(b);
        }
        let choice = choose::choose(!self.skip_support_check)?;
        let exe = crate::core::exe::installed()?;
        let cfg_path = config_path(&crate::core::config::real_env)?;
        let env = crate::core::config::process_env_overrides()?;
        let be: Box<dyn Backend + Send + Sync> = match (choice.kind, self.test_units) {
            (Kind::Systemd, true) => Box::new(Systemd::new(self.cfg.clone(), cfg_path, exe, &test_prefix()?, TEST_JOBS_SLICE).with_memory_max(TEST_MEMORY).with_config_env(env)),
            (Kind::Systemd, false) => Box::new(Systemd::new(self.cfg.clone(), cfg_path, exe, "job-", "jobs.slice").with_config_env(env)),
            (Kind::Posix, true) => Box::new(Posix::new(self.cfg.clone(), cfg_path, exe, &test_prefix()?).with_memory_max(TEST_MEMORY).with_config_env(env)),
            (Kind::Posix, false) => Box::new(Posix::new(self.cfg.clone(), cfg_path, exe, Posix::PREFIX).with_config_env(env)),
        };
        Ok(self.be.get_or_init(|| (choice, be)))
    }

    /// The slice a new job of `project` runs in.
    pub fn slice_for(&self, project: &str) -> String {
        if self.test_units {
            TEST_SLICE.to_string()
        } else {
            slice_for(project)
        }
    }

    /// Every job record, oldest first (a damaged file is counted, not fatal; see `Scan`).
    pub fn jobs(&self) -> Res<Vec<JobRecord>> {
        Ok(all_jobs(&self.state)?.jobs)
    }

    /// Exact id, else a unique id prefix or suffix (4 or more characters), else a `--name` (the most recent, unless several
    /// are live).
    pub fn find(&self, key: &str) -> Res<JobRecord> {
        // A whole id names its own file: read that one, not every record (on 2 Jan 2027 `job wait ID` took 0.5 s to start
        // and held 44 MB for as long as it waited, for reading 9,887 records to find one). A file that is missing, damaged or
        // holds another id is left to the scan below, which answers as before.
        // fallback: none: a file that cannot be read is found, or reported, by the scan of every record below
        let own = if crate::core::record::is_job_id(key) { self.state.read_job_opt(key).ok().flatten() } else { None };
        if let Some(j) = own.filter(|j| j.id() == key) {
            return Ok(j);
        }
        let jobs = self.jobs()?;
        if let Some(j) = jobs.iter().find(|j| j.id() == key) {
            return Ok(j.clone());
        }
        let frag: Vec<&JobRecord> = jobs.iter().filter(|j| key.chars().count() >= 4 && (j.id().starts_with(key) || j.id().ends_with(key))).collect();
        let named: Vec<&JobRecord> = jobs.iter().filter(|j| j.str("name") == Some(key)).collect();
        if frag.len() > 1 {
            let ids: Vec<&str> = frag.iter().map(|j| j.id()).collect();
            return Err(Fail::Msg(format!("job: {} matches several jobs: {}", py_repr(key), ids.join(", "))));
        }
        if let Some(j) = frag.first() {
            return Ok((*j).clone());
        }
        let live: Vec<&&JobRecord> = named.iter().filter(|j| j.is_live()).collect();
        if live.len() > 1 {
            let ids: Vec<&str> = live.iter().map(|j| j.id()).collect();
            return Err(Fail::Msg(format!("job: several live jobs are named {}: {}; use the id", py_repr(key), ids.join(", "))));
        }
        if let Some(j) = live.first() {
            return Ok((***j).clone());
        }
        if let Some(j) = named.last() {
            return Ok((*j).clone());
        }
        Err(Fail::Msg(format!("job: no job matches {} (see `job ls -a`)", py_repr(key))))
    }
}

/// Python's `repr()` of a string: single quotes unless the text holds a single quote and no double quote.
pub fn py_repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

/// The name a job gets as its owner: `--by`, else `$JOB_BY`, else `session-<first 8 of $CLAUDE_CODE_SESSION_ID>`, else `unknown`.
pub fn who_am_i(by: Option<&str>) -> String {
    if let Some(b) = by.filter(|b| !b.is_empty()) {
        return b.to_string();
    }
    if let Some(b) = crate::core::config::real_env("JOB_BY").filter(|b| !b.is_empty()) {
        return b;
    }
    match crate::core::config::real_env("CLAUDE_CODE_SESSION_ID").filter(|s| !s.is_empty()) {
        Some(s) => format!("session-{}", s.chars().take(8).collect::<String>()),
        None => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_as_python() {
        assert_eq!(py_repr("not-a-time"), "'not-a-time'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\\b"), "'a\\\\b'");
        assert_eq!(py_repr("it's \"x\""), "'it\\'s \"x\"'");
    }
}
