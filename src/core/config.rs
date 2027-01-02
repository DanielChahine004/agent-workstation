//! Config (design section 7): one TOML file, each key overridable by an environment variable.
//!
//! File: `$JOB_CONFIG`, else `$XDG_CONFIG_HOME/job/config.toml`, else `~/.config/job/config.toml`. A missing file means
//! defaults; an unknown key or a bad value is an error that names the key. An empty environment variable counts as unset.

use super::slots::{SlotDef, SlotName, Slots};
use super::state::State;
use crate::run::gpuauto::{CpuMemMax, CPU_MEM_MAX_DEFAULT};
use super::units::{fmt_bytes, parse_size, typed_size, AnalyticsFile, StaleAfter, DiskFloor, DiskWarn, GpuIdleRule, HostReserve, Percent};
use super::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub state_dir: PathBuf,
    pub host: String,
    pub port: u16,
    pub reserve_threads: u32,
    /// Threads kept for the host (`host_reserve_threads`); the budget keeps the larger of this and `reserve_threads`.
    pub host_reserve: HostReserve,
    /// The folder the disk scan measures (`du_root`); `/` unless a test server is given a small one.
    pub du_root: PathBuf,
    /// Bytes; None = 75 % of RAM, worked out by [`Config::mem_cap`].
    pub mem_cap_set: Option<u64>,
    /// No job is accepted or started while a disk it would fill has less free than this (`disk_floor`; `run::diskfloor`).
    pub disk_floor: DiskFloor,
    /// Under this much free the user is told once (`disk_warn`; `run::diskwarn`); 0 = off, else above `disk_floor`.
    pub disk_warn: DiskWarn,
    /// Tests only (`JOBRS_TEST_FREE`, read where `JOBRS_TEST_UNITS` is set): a file that says what the disk floor finds free.
    pub test_free: Option<PathBuf>,
    pub project_roots: Vec<PathBuf>,
    pub opt_root: PathBuf,
    pub win_code: Option<PathBuf>,
    pub claude_homes: Vec<PathBuf>,
    /// Whether `claude_homes` was set (file or environment), not defaulted.
    pub claude_homes_set: bool,
    pub desktop_sessions: Option<PathBuf>,
    pub roster: PathBuf,
    pub away_file: PathBuf,
    pub away_log: PathBuf,
    pub claude_cmd: String,
    /// Whether `claude_cmd` was set (file or environment), not defaulted.
    pub claude_cmd_set: bool,
    pub claude_win_exe: Option<String>,
    pub claude_win_cwd: Option<String>,
    /// The Windows folder the nudge and delivery runs start in (Python `NUDGE_WIN_CWD`); none means such a run fails naming this key.
    pub nudge_win_cwd: Option<String>,
    pub bugs_ledger_cmd: Option<String>,
    /// The Python CLI that runs the commands this tool has not ported (`job connector`, `upstream`, ...): a command line split on
    /// whitespace, e.g. `/usr/bin/python3 /home/user/opt/jobs/job.py`. None means such a command fails naming this key.
    pub python_cli: Option<String>,
    pub upstream_owner: Option<String>,
    /// Title of the session the queue watch tells of a stalled queue and of an idle machine with waiters (`queue_watch_tell`);
    /// none means those are recorded and told to nobody.
    pub queue_watch_tell: Option<String>,
    /// The GitHub user whose repositories `/api/repos` lists (Python `REPOS_OWNER`); none means that route says so.
    pub github_owner: Option<String>,
    pub upstream_wake_session: Option<String>,
    pub exp_build_file: Option<PathBuf>,
    /// The folder an agent writes pull-request review files to (`*.review.json`); without it the review page has nothing.
    pub review_dir: Option<PathBuf>,
    pub correspondence_check_cmd: Option<String>,
    pub win_python: Option<String>,
    pub wsl_vhdx: Option<PathBuf>,
    pub backups_dir: PathBuf,
    pub backups_keep: u32,
    /// The cluster machines of `job run --on` (Python `JOB_MACHINES`): one table per machine.
    pub machines_file: PathBuf,
    /// The system apps: one folder per app (`app.toml` and its page), found without a rebuild (`web::apps`).
    pub apps_dir: PathBuf,
    /// The link tiles of the Apps tab (Python's `apps.json`); none set means no link tiles.
    pub apps_json: Option<PathBuf>,
    /// Where the tiles' preview pictures are kept.
    pub app_previews_dir: PathBuf,
    /// The command that makes the previews, run as `CMD --apps <apps_json> --dir <app_previews_dir>`; none means no previews are made.
    pub app_previews_cmd: Option<String>,
    /// Hand-written project labels (`[project_labels]` in the file, no environment variable): project name or last folder -> label.
    pub project_labels: Vec<(String, String)>,
    /// Display aliases of renamed project folders (`[project_aliases]` in the file, no environment variable): old name -> current name.
    pub project_aliases: Vec<(String, String)>,
    /// Machines `job run --on` never uses, whatever the machine list says (`never_on`): hosts that banned this PC.
    pub never_on: Vec<String>,
    /// Addresses no command card pushes to (`command_never`): text such as `github.com/owner/`, matched without case.
    pub command_never: Vec<String>,
    /// Folders that hold the sessions' scratch (`scratch_roots`): an `rm` card strictly below one may delete test fixtures named `.git` or
    /// `.claude`. Unset: none.
    pub scratch_roots: Vec<PathBuf>,
    /// SSH aliases of the cluster machines drawn on the Map (`cluster_nodes`); none means no cluster view.
    pub cluster_nodes: Vec<String>,
    /// The name the Map prints over the cluster view (`cluster_label`).
    pub cluster_label: String,
    /// Title of the session that is never nudged (`coordinator_session`).
    pub coordinator_session: String,
    /// The command `job testproof` runs one test target with (`testproof_cmd`, holding `{name}` or `{file}`); none means
    /// its `--cmd`, or the Cargo default in a Cargo repository.
    pub testproof_cmd: Option<String>,
    /// The stand-in of `job loop` (`[loop] models`): the models asked in turn; the first that answers decides.
    pub loop_models: Vec<String>,
    /// The model that tries to break the stand-in's decision (`[loop] challenger`).
    pub loop_challenger: String,
    /// The user's concerns the stand-in reads (`[loop] concerns`); none means the stand-in refuses to answer.
    pub loop_concerns: Option<PathBuf>,
    /// The most stand-in model calls of one local day, over all projects (`[loop] day_calls`).
    pub loop_day_calls: u32,
    /// Globs the stand-in's model calls may not read (`[loop] deny_read`): sealed truth and secrets.
    pub loop_deny_read: Vec<String>,
    /// GitHub `OWNER/REPO` whose releases are the main line of the Versions page (`update_repo`).
    pub update_repo: String,
    /// Forks added with `job version fork add OWNER/REPO` (`forks`): their releases hang below the main tag they are based on.
    pub forks: Vec<String>,
    /// `auto` takes each new release of the line in use when the dashboard is idle; `stay` only shows it (`update`).
    pub update: UpdateMode,
    /// Where the downloaded releases are kept (`versions_dir`); none means `<XDG data home or ~/.local/share>/job/versions`.
    pub versions_dir: Option<PathBuf>,
    /// The JSON file with the sealed-folder rule (`sealed_rule`); none means `job run` hides nothing (the lockout is off).
    pub sealed_rule: Option<PathBuf>,
    /// The voice server's address that says whether a call is live (`voice_call_url`): GET answers `{"live": bool, ...}`.
    /// Unset means no call is ever known to be live.
    pub voice_call_url: Option<String>,
    /// How long one request of a session's selector question is held for a tap with "Answer by tap" on (`tap_hold`, a time such as "10m";
    /// default 10 minutes). The question hook's own limits must be longer.
    pub tap_hold: std::time::Duration,
    /// How long `job serve` lets the requests in flight finish after SIGTERM (`stop_grace`, default 20 s, at most 25 s: the
    /// service manager kills the process at [`SERVICE_STOP_S`]).
    pub stop_grace: std::time::Duration,
    /// A `--gpu` job under this share of GPU use for this long, while another waits for the GPU, is named in its session's job
    /// news (`gpu_idle_after`, a time such as "10m"; `gpu_idle_under_pct`; `run::gpuidle`).
    pub gpu_idle: GpuIdleRule,
    /// A GPU job that starts without the user's OK waits while running CPU jobs hold more than this (`[gpu]
    /// auto_start_max_cpu_mem`, default "12G"; `run::gpuauto`).
    pub gpu_auto_cpu_max: CpuMemMax,
    /// Another tool's history file, whose age the dashboard shows once it is old (`analytics_history`; `web::analytics`).
    pub analytics_history: AnalyticsFile,
    /// `analytics_history_stale_after`, a time such as "26h".
    pub analytics_stale_after: StaleAfter,
    /// The named slots of `job run --slot` (`[slots.NAME]`: `count`, optional `paths`, one folder per slot).
    pub slots: Slots,
    /// The VPN whose uptime the dashboard shows (`[vpn]`); none means nothing is read and nothing is shown.
    pub vpn: Option<VpnConfig>,
    /// With `[vpn] limit`: the user is told when this long is left of a connection (`vpn_warn_before`).
    pub vpn_warn_before: std::time::Duration,
    /// How long an `--on` job whose ssh link dropped is followed again before it fails (`link_lost_for`; `run::linklost`).
    pub link_lost_for: LinkLostFor,
    /// Between attempts to follow it again: the VPN check's own period. Tests only may shorten it (`JOBRS_TEST_LINK_RETRY`, seconds,
    /// read where `JOBRS_TEST_UNITS` is set).
    pub link_retry: std::time::Duration,
    /// Before a waiting runner asks an updated binary that refused it once more (`run::handover`). Tests only may shorten it
    /// (`JOBRS_TEST_HANDOVER_RETRY`, seconds, read where `JOBRS_TEST_UNITS` is set).
    pub handover_retry: std::time::Duration,
    /// How long an attempt may take to reach the machine before it is ended: ssh's `ConnectTimeout` and 30 s for the machine's
    /// login shell and shared disk. Tests only may shorten it (`JOBRS_TEST_LINK_REACH`, seconds).
    pub link_reach: std::time::Duration,
    /// How long a start that got no answer is asked about ([`crate::run::linklost::START_UNKNOWN_FOR`]). Tests only may shorten it
    /// (`JOBRS_TEST_LINK_START`, seconds).
    pub link_start: std::time::Duration,
    /// The `ServerAlive` probes of an `--on` run's ssh calls (`ssh_alive_interval` seconds, `ssh_alive_count`).
    pub ssh_alive: crate::run::on::SshAlive,
    /// Each job waiting on this PC records why it would not move to the cluster (`[autoon] reasons`, default true;
    /// `run::notmoved`).
    pub autoon_reasons: bool,
    /// A job that ends in time may pass a waiter that cannot start yet (`run::backfill`); false: strict first come first served.
    pub backfill: bool,
    /// A job is sized at 1.25 x the most its last runs held (`run::memcheck::need`); false: at `--mem`, else the older estimate.
    pub reserve_from_history: bool,
    /// Days and megabytes the memory log keeps (`run::memlog`).
    pub mem_log_days: u32,
    pub mem_log_mb: u32,
    /// A weighty act asked by voice waits for the user's tap, a question naming a hard-to-undo act needs the tap, and step
    /// approval, a waiting item's Done and the switch "Answer by voice" are closed to voice (`voice_acts_need_tap`; default
    /// false: the spoken yes is enough).
    pub voice_acts_need_tap: bool,
    /// A session that `job session propose` asks for waits for the user's Go (`session_needs_go`; default false: the dashboard
    /// starts it).
    pub session_needs_go: bool,
    /// The most proposed sessions the dashboard starts by itself in an hour (`session_auto_per_hour`); the rest wait for Go.
    pub session_auto_per_hour: u32,
}

/// `[vpn]`: how to tell that the VPN is up. At least one of `process` and `interface` is set.
#[derive(Debug, Clone, PartialEq)]
pub struct VpnConfig {
    /// A Windows process that starts when the VPN connects.
    pub process: Option<String>,
    /// A name or description (`*`, `?`) of a Windows network interface that is connected only while the VPN is up.
    pub interface: Option<String>,
    /// The provider's limit on one session, in seconds (`limit = "12h"`).
    pub limit_s: Option<f64>,
    /// Where to sign in again (`signin_url`, `JOB_VPN_SIGNIN_URL`): the VPN's notices and Waiting item link to it.
    pub signin_url: Option<SigninUrl>,
    /// The Windows helper that reconnects it (`reconnect_cmd` with `reconnect_token_file`); none means no Reconnect button.
    pub reconnect: Option<ReconnectConfig>,
    /// The live view of the sign-in page (`view_cmd` with `view_host`); none means no view.
    pub view: Option<ViewConfig>,
}

/// `[vpn] view_cmd`, `view_host`, `view_login` and `view_devices`. The view needs `reconnect_cmd`: it is open only during its runs, and its one-use token is
/// written beside `reconnect_token_file`.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewConfig {
    /// The helper program (`view_cmd`), run as `vpn view --token HEX`: a full path, no shell.
    pub cmd: PathBuf,
    /// `vpn-view-token` in the folder of `reconnect_token_file`.
    pub token_file: PathBuf,
    /// The private network address the view answers on, as the Host header names it (`view_host`).
    pub host: String,
    /// The private network login that may view (`view_login`), compared exactly.
    pub login: String,
    /// The private network addresses of the devices that may view (`view_devices`); with none no view opens.
    pub devices: Vec<std::net::IpAddr>,
    /// The view ends after this long; 10 minutes (`JOBRS_TEST_VIEW_LIMIT_S` in a test).
    pub limit: std::time::Duration,
    /// The view ends when no page asked for a frame for this long; 30 s (`JOBRS_TEST_VIEW_IDLE_S` in a test).
    pub idle: std::time::Duration,
}

/// `[vpn] reconnect_cmd` and `reconnect_token_file`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconnectConfig {
    /// The helper program (`reconnect_cmd`, `JOB_VPN_RECONNECT_CMD`): a full path, run with fixed arguments and no shell. The file
    /// may be absent (a drive not mounted): that is checked when it is used (`web::vpn_reconnect`).
    pub cmd: PathBuf,
    /// Where each start's one-use token is written for the helper to read.
    pub token_file: PathBuf,
}

/// An `http` or `https` address.
#[derive(Debug, Clone, PartialEq)]
pub struct SigninUrl(String);

impl SigninUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(s: &str, source: &str) -> Result<SigninUrl> {
        let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://"));
        match rest {
            Some(r) if !r.is_empty() && !r.starts_with('/') && !s.chars().any(|c| c.is_whitespace() || c.is_control()) => Ok(SigninUrl(s.to_string())),
            _ => Err(Error::Config(format!("[vpn] signin_url ({source}) must be an http or https address, got {s:?}"))),
        }
    }
}

/// The `update` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    Auto,
    Stay,
}

impl UpdateMode {
    pub fn word(self) -> &'static str {
        match self {
            UpdateMode::Auto => "auto",
            UpdateMode::Stay => "stay",
        }
    }
}

/// `link_lost_for`: the time, and the words that set it (they name it in a job's cause).
#[derive(Debug, Clone, PartialEq)]
pub struct LinkLostFor {
    pub limit: std::time::Duration,
    pub text: String,
}

/// The main line unless the config names another.
pub const DEFAULT_UPDATE_REPO: &str = "DanielChahine004/agent-workstation";

#[derive(Clone, Copy)]
enum Kind {
    Path,
    PathList,
    Str,
    StrList,
    Bool,
    U16,
    U32,
    Size,
}

/// (key, environment variable, kind). The env names are the table of design section 7; where that table gives one variable
/// for two keys (`JOB_BACKUPS`), the second key gets `<name>_KEEP`.
const KEYS: &[(&str, &str, Kind)] = &[
    ("state_dir", "JOBS_STATE", Kind::Path),
    ("host", "JOB_HOST", Kind::Str),
    ("port", "JOB_PORT", Kind::U16),
    ("reserve_threads", "JOB_RESERVE", Kind::U32),
    ("host_reserve_threads", "JOB_HOST_RESERVE", Kind::U32),
    ("du_root", "JOB_DU_ROOT", Kind::Path),
    ("mem_cap", "JOBS_MEM_CAP", Kind::Size),
    ("disk_floor", "JOB_DISK_FLOOR", Kind::Size),
    ("disk_warn", "JOB_DISK_WARN", Kind::Size),
    ("vpn_warn_before", "JOB_VPN_WARN_BEFORE", Kind::Str),
    ("link_lost_for", "JOB_LINK_LOST_FOR", Kind::Str),
    ("ssh_alive_interval", "JOB_SSH_ALIVE_INTERVAL", Kind::U32),
    ("ssh_alive_count", "JOB_SSH_ALIVE_COUNT", Kind::U32),
    ("gpu_idle_after", "JOB_GPU_IDLE_AFTER", Kind::Str),
    ("analytics_history", "JOB_ANALYTICS_HISTORY", Kind::Path),
    ("analytics_history_stale_after", "JOB_ANALYTICS_HISTORY_STALE_AFTER", Kind::Str),
    ("gpu_idle_under_pct", "JOB_GPU_IDLE_UNDER_PCT", Kind::U32),
    ("project_roots", "JOB_PROJECT_ROOTS", Kind::PathList),
    ("opt_root", "JOBS_OPT", Kind::Path),
    ("win_code", "JOBS_WIN_CODE", Kind::Path),
    ("claude_homes", "JOB_CLAUDE_HOMES", Kind::PathList),
    ("desktop_sessions", "JOB_DESKTOP_SESSIONS", Kind::Path),
    ("roster", "JOB_ROSTER", Kind::Path),
    ("away_file", "JOB_AWAY_FILE", Kind::Path),
    ("away_log", "JOB_AWAY_LOG", Kind::Path),
    ("claude_cmd", "JOBS_CLAUDE_WSL", Kind::Str),
    ("claude_win_exe", "JOBS_CLAUDE_EXE", Kind::Str),
    ("claude_win_cwd", "JOB_CLAUDE_WIN_CWD", Kind::Str),
    ("nudge_win_cwd", "JOB_NUDGE_WIN_CWD", Kind::Str),
    ("bugs_ledger_cmd", "JOB_BUGS_LEDGER", Kind::Str),
    ("python_cli", "JOB_PYTHON_CLI", Kind::Str),
    ("testproof_cmd", "JOB_TESTPROOF_CMD", Kind::Str),
    ("upstream_owner", "JOB_UPSTREAM_OWNER", Kind::Str),
    ("queue_watch_tell", "JOB_QUEUE_WATCH_TELL", Kind::Str),
    ("github_owner", "JOB_GITHUB_OWNER", Kind::Str),
    ("upstream_wake_session", "JOB_UPSTREAM_WAKE_SESSION", Kind::Str),
    ("exp_build_file", "JOB_EXP_BUILD_FILE", Kind::Path),
    ("review_dir", "JOB_REVIEW_DIR", Kind::Path),
    ("correspondence_check_cmd", "CORRESPONDENCE_HOOKS_DIR", Kind::Str),
    ("win_python", "JOB_WIN_PYTHON", Kind::Str),
    ("wsl_vhdx", "JOB_WSL_VHDX", Kind::Path),
    ("backups_dir", "JOB_BACKUPS", Kind::Path),
    ("backups_keep", "JOB_BACKUPS_KEEP", Kind::U32),
    ("machines_file", "JOB_MACHINES", Kind::Path),
    ("update_repo", "JOB_UPDATE_REPO", Kind::Str),
    ("forks", "JOB_FORKS", Kind::StrList),
    ("update", "JOB_UPDATE", Kind::Str),
    ("versions_dir", "JOB_VERSIONS_DIR", Kind::Path),
    ("apps_dir", "JOB_APPS_DIR", Kind::Path),
    ("apps_json", "JOB_APPS_JSON", Kind::Path),
    ("app_previews_dir", "JOB_APP_PREVIEWS_DIR", Kind::Path),
    ("app_previews_cmd", "JOB_APP_PREVIEWS_CMD", Kind::Str),
    ("cluster_nodes", "JOB_CLUSTER_NODES", Kind::StrList),
    ("cluster_label", "JOB_CLUSTER_LABEL", Kind::Str),
    ("coordinator_session", "JOB_COORDINATOR_SESSION", Kind::Str),
    ("never_on", "JOB_NEVER_ON", Kind::StrList),
    ("command_never", "JOB_COMMAND_NEVER", Kind::StrList),
    ("scratch_roots", "JOB_SCRATCH_ROOTS", Kind::PathList),
    ("sealed_rule", "JOB_SEALED_RULE", Kind::Path),
    ("voice_call_url", "JOB_VOICE_CALL_URL", Kind::Str),
    ("tap_hold", "JOB_TAP_HOLD", Kind::Str),
    ("stop_grace", "JOB_STOP_GRACE", Kind::Str),
    ("backfill", "JOB_BACKFILL", Kind::Bool),
    ("reserve_from_history", "JOB_RESERVE_FROM_HISTORY", Kind::Bool),
    ("mem_log_days", "JOB_MEM_LOG_DAYS", Kind::U32),
    ("mem_log_mb", "JOB_MEM_LOG_MB", Kind::U32),
    ("voice_acts_need_tap", "JOB_VOICE_ACTS_NEED_TAP", Kind::Bool),
    ("session_needs_go", "JOB_SESSION_NEEDS_GO", Kind::Bool),
    ("session_auto_per_hour", "JOB_SESSION_AUTO_PER_HOUR", Kind::U32),
];

const STOP_GRACE_DEFAULT_S: u64 = 20;
/// How long the installed services give a process after SIGTERM before SIGKILL (`TimeoutStopSec`, `ExitTimeOut`, `job`'s own stop).
pub const SERVICE_STOP_S: u64 = STOP_GRACE_DEFAULT_S + 15;
/// The longest `stop_grace`: the server ends by itself well before the service manager kills it.
const STOP_GRACE_MAX_S: f64 = (SERVICE_STOP_S - 10) as f64;

/// A value from the file or the environment, before it is typed.
enum Raw {
    Toml(toml::Value),
    Env(String),
}

/// Environment lookup: name -> value (unset = None).
pub type EnvFn<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The process environment: `None` when `name` is unset; a value that is not valid UTF-8 is logged and counted as a fallback, then treated as unset.
pub fn real_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) => Some(v),
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => {
            crate::core::fallback::used_once(name, "environment variable", format!("{name}: {e}"), "unset");
            None
        }
    }
}

/// `OWNER/REPO` as GitHub names them (letters, digits, `-`, `_`, `.`), or an error naming the key.
fn repo_name(key: &str, v: Option<String>) -> Result<Option<String>> {
    let Some(v) = v else { return Ok(None) };
    if crate::core::versions::valid_repo(&v) {
        Ok(Some(v))
    } else {
        Err(Error::Config(format!("key `{key}`: expected a GitHub name like OWNER/REPO, got {v:?}")))
    }
}

fn env_nonempty(env: EnvFn, name: &str) -> Option<String> {
    env(name).filter(|v| !v.is_empty())
}

/// Make a path absolute against the current folder (no symlink resolution). A unit runs in the job's folder, so a relative
/// path handed to it would name a different place.
fn absolute(p: PathBuf, what: &str) -> Result<PathBuf> {
    std::path::absolute(&p).map_err(|e| Error::Config(format!("{what}: cannot make {} absolute: {e}", p.display())))
}

#[cfg(target_os = "linux")]
pub fn default_host_reserve() -> Result<HostReserve> {
    let p = Path::new("/proc/sys/kernel/osrelease");
    Ok(HostReserve::default_for(&std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?))
}

/// WSL's kernel is Linux: any other system is no guest of a host.
#[cfg(not(target_os = "linux"))]
pub fn default_host_reserve() -> Result<HostReserve> {
    Ok(HostReserve(0))
}

/// Path of the config file (absolute).
pub fn config_path(env: EnvFn) -> Result<PathBuf> {
    let home = home(env)?;
    if let Some(p) = env_nonempty(env, "JOB_CONFIG") {
        return absolute(expand(&p, &home, "JOB_CONFIG")?, "JOB_CONFIG");
    }
    Ok(match env_nonempty(env, "XDG_CONFIG_HOME") {
        Some(x) => absolute(PathBuf::from(x).join("job/config.toml"), "XDG_CONFIG_HOME")?,
        None => home.join(".config/job/config.toml"),
    })
}

/// Every config variable set (and not empty) in `env`, as `(name, value)`, for the unit of a job: the runner there must
/// resolve the same config as the command that started it. Path values are made absolute. `JOBS_STATE` is left out (the
/// launcher passes the resolved state folder) as is `JOB_CONFIG` (passed with the resolved file).
pub fn env_overrides(env: EnvFn) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (_, var, kind) in KEYS {
        if *var == "JOBS_STATE" {
            continue;
        }
        let Some(v) = env_nonempty(env, var) else { continue };
        let v = match kind {
            Kind::Path => abs_text(&v, var)?,
            Kind::PathList => v.split(':').map(|p| if p.is_empty() { Ok(String::new()) } else { abs_text(p, var) }).collect::<Result<Vec<_>>>()?.join(":"),
            _ => v,
        };
        out.push((var.to_string(), v));
    }
    // not a config key: the mark of a session that started by itself, which a job it starts keeps (`gocard::AUTO_ENV`)
    if let Some(v) = env_nonempty(env, crate::gocard::AUTO_ENV) {
        out.push((crate::gocard::AUTO_ENV.to_string(), v));
    }
    Ok(out)
}

fn abs_text(p: &str, var: &str) -> Result<String> {
    if p.starts_with('/') || p.starts_with('~') {
        Ok(p.to_string())
    } else {
        Ok(absolute(PathBuf::from(p), var)?.display().to_string())
    }
}

/// [`env_overrides`] of this process's environment.
pub fn process_env_overrides() -> Result<Vec<(String, String)>> {
    env_overrides(&real_env)
}

fn home(env: EnvFn) -> Result<PathBuf> {
    env_nonempty(env, "HOME").map(PathBuf::from).ok_or_else(|| Error::Config("HOME is not set".into()))
}

fn expand(s: &str, home: &Path, what: &str) -> Result<PathBuf> {
    if s == "~" {
        Ok(home.to_path_buf())
    } else if let Some(rest) = s.strip_prefix("~/") {
        Ok(home.join(rest))
    } else if s.starts_with('~') {
        Err(Error::Config(format!("{what}: `~user` paths are not supported: {s:?}")))
    } else {
        Ok(PathBuf::from(s))
    }
}

/// The state folder as far as a config that does not load still names it: `JOBS_STATE`, else the file's `state_dir`.
pub fn state_dir_of_unreadable(env: EnvFn) -> Option<PathBuf> {
    if let Some(dir) = env_nonempty(env, "JOBS_STATE") {
        return Some(PathBuf::from(dir));
    }
    // fallback: a file that cannot be read names no folder; the caller says what it could not record
    let table: toml::Table = std::fs::read_to_string(config_path(env).ok()?).ok()?.parse().ok()?;
    let named = expand(table.get("state_dir")?.as_str()?, &home(env).ok()?, "state_dir").ok(); // fallback: a path that cannot be expanded is no folder
    named.filter(|p| p.is_absolute())
}

impl Config {
    /// Load from the real environment and the config file.
    pub fn load() -> Result<Config> {
        let path = config_path(&real_env)?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io("read config", &path, e)),
        };
        Self::parse(text.as_deref(), &path.display().to_string(), &real_env)
    }

    /// Build a config from the file's text (None = no file) and an environment lookup. `file_name` is only for messages.
    pub fn parse(file: Option<&str>, file_name: &str, env: EnvFn) -> Result<Config> {
        let home = home(env)?;
        let table: toml::Table = match file {
            Some(t) => t.parse().map_err(|e| Error::Config(format!("{file_name}: {e}")))?,
            None => toml::Table::new(),
        };
        for k in table.keys() {
            if !KEYS.iter().any(|(name, ..)| name == k) && k != "project_labels" && k != "project_aliases" && k != "loop" && k != "vpn" && k != "slots" && k != "autoon" && k != "gpu" {
                return Err(Error::Config(format!("unknown key `{k}` in {file_name}")));
            }
        }
        let mut raw: HashMap<&str, (Raw, String)> = HashMap::new();
        for (key, var, _) in KEYS {
            if let Some(v) = env_nonempty(env, var) {
                raw.insert(key, (Raw::Env(v), format!("env {var}")));
            } else if let Some(v) = table.get(*key) {
                raw.insert(key, (Raw::Toml(v.clone()), file_name.to_string()));
            }
        }
        let t = Typed { raw, home: &home };
        let LoopTable { models: loop_models, challenger: loop_challenger, concerns: loop_concerns, deny_read: loop_deny_read, day_calls: loop_day_calls } = loop_table(&table, &home, file_name)?;

        // fallback: optional config key: absent means its documented default (15G)
        let disk_floor = t.floor("disk_floor")?.unwrap_or(DiskFloor::DEFAULT);
        // fallback: optional config key: absent means its documented default (55G)
        let disk_warn = t.warn("disk_warn")?.unwrap_or(DiskWarn::DEFAULT);
        if disk_warn.bytes() != 0 && disk_warn.bytes() <= disk_floor.bytes() {
            let size = |n: u64| fmt_bytes(Some(n as f64));
            return Err(Error::Config(format!("disk_warn {} is not above disk_floor {}: raise disk_warn, or set it to 0 to turn the warning off", size(disk_warn.bytes()), size(disk_floor.bytes()))));
        }
        // fallback: optional config key: absent means its documented default
        let xdg_state = env_nonempty(env, "XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/state"));
        let claude = home.join(".claude");
        // fallback: optional config key: absent means its documented default
        let port = t.u32("port", 1, 65535)?.unwrap_or(8765);
        Ok(Config {
            loop_models,
            loop_challenger,
            loop_concerns,
            loop_day_calls,
            loop_deny_read,
            // fallback: optional config key: absent means its documented default
            state_dir: absolute(t.path("state_dir")?.unwrap_or_else(|| xdg_state.join("job")), "state_dir")?,
            // fallback: optional config key: absent means its documented default
            host: t.str("host")?.unwrap_or_else(|| "127.0.0.1".into()),
            port: u16::try_from(port).expect("range checked"),
            // fallback: optional config key: absent means its documented default
            reserve_threads: t.u32("reserve_threads", 0, u32::MAX)?.unwrap_or(2),
            host_reserve: match t.u32("host_reserve_threads", 0, u32::MAX)? {
                Some(n) => HostReserve(n),
                None => default_host_reserve()?,
            },
            // fallback: optional config key: absent means the whole disk
            du_root: absolute(t.path("du_root")?.unwrap_or_else(|| "/".into()), "du_root")?,
            mem_cap_set: t.size("mem_cap")?,
            disk_floor,
            disk_warn,
            test_free: env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, "JOBRS_TEST_FREE")).map(PathBuf::from),
            // fallback: optional config key: absent means its documented default
            project_roots: t.paths("project_roots")?.unwrap_or_else(|| vec![home.join("Code")]),
            // fallback: optional config key: absent means its documented default
            opt_root: t.path("opt_root")?.unwrap_or_else(|| home.join("opt")),
            win_code: t.path("win_code")?,
            // fallback: optional config key: absent means its documented default
            claude_homes_set: t.raw.contains_key("claude_homes"),
            // fallback: optional config key: absent means its documented default (the Claude home of this user)
            claude_homes: t.paths("claude_homes")?.unwrap_or_else(|| vec![claude.clone()]),
            desktop_sessions: t.path("desktop_sessions")?,
            // fallback: optional config key: absent means its documented default
            roster: t.path("roster")?.unwrap_or_else(|| claude.join("roster.md")),
            // fallback: optional config key: absent means its documented default
            away_file: t.path("away_file")?.unwrap_or_else(|| claude.join("away-mode.md")),
            // fallback: optional config key: absent means its documented default
            away_log: t.path("away_log")?.unwrap_or_else(|| claude.join("away-log.md")),
            // fallback: optional config key: absent means its documented default
            claude_cmd_set: t.raw.contains_key("claude_cmd"),
            // fallback: optional config key: absent means its documented default, and `claude_cmd_set` says it was absent
            claude_cmd: t.str("claude_cmd")?.unwrap_or_else(|| "claude".into()),
            claude_win_exe: t.str("claude_win_exe")?,
            claude_win_cwd: t.str("claude_win_cwd")?,
            nudge_win_cwd: t.str("nudge_win_cwd")?,
            bugs_ledger_cmd: t.str("bugs_ledger_cmd")?,
            python_cli: t.str("python_cli")?,
            testproof_cmd: t.str("testproof_cmd")?,
            upstream_owner: t.str("upstream_owner")?,
            queue_watch_tell: t.str("queue_watch_tell")?,
            github_owner: t.str("github_owner")?,
            upstream_wake_session: t.str("upstream_wake_session")?,
            exp_build_file: t.path("exp_build_file")?,
            review_dir: t.path("review_dir")?,
            correspondence_check_cmd: t.str("correspondence_check_cmd")?,
            win_python: t.str("win_python")?,
            wsl_vhdx: t.path("wsl_vhdx")?,
            // fallback: optional config key: absent means its documented default
            backups_dir: t.path("backups_dir")?.unwrap_or_else(|| home.join(".local/state/job-backups")),
            // fallback: optional config key: absent means its documented default
            backups_keep: t.u32("backups_keep", 1, u32::MAX)?.unwrap_or(14),
            // fallback: optional config key: absent means its documented default
            machines_file: t.path("machines_file")?.unwrap_or_else(|| home.join(".config/jobs/machines.toml")),
            // fallback: optional config key: absent means its documented default (the main line)
            update_repo: repo_name("update_repo", t.str("update_repo")?)?.unwrap_or_else(|| DEFAULT_UPDATE_REPO.into()),
            // fallback: optional config key: absent means no forks
            forks: t.strs("forks")?.unwrap_or_default().into_iter().map(|f| repo_name("forks", Some(f)).map(|r| r.expect("given"))).collect::<Result<Vec<_>>>()?,
            update: match t.str("update")?.as_deref() {
                // fallback: optional config key: absent means "stay": nothing changes without the user's tap
                None | Some("stay") => UpdateMode::Stay,
                Some("auto") => UpdateMode::Auto,
                Some(other) => return Err(Error::Config(format!("key `update`: expected \"auto\" or \"stay\", got {other:?}"))),
            },
            versions_dir: t.path("versions_dir")?,
            analytics_history: match t.path("analytics_history")? {
                Some(p) => AnalyticsFile::Configured(p),
                // fallback: optional config key: absent means its documented default, read only if it exists
                None => AnalyticsFile::Default(absolute(t.path("state_dir")?.unwrap_or_else(|| xdg_state.join("job")), "state_dir")?.join("analytics/history.jsonl")),
            },
            analytics_stale_after: match t.str("analytics_history_stale_after")? {
                Some(s) => crate::core::when::eta_seconds(&s)
                    .filter(|x| *x > 0.0)
                    .map(|x| StaleAfter(std::time::Duration::from_secs_f64(x)))
                    .ok_or_else(|| Error::Config(format!("key `analytics_history_stale_after`: expected a time above 0 such as \"26h\", got {s:?}")))?,
                // fallback: optional config key: absent means its documented default
                None => StaleAfter::DEFAULT,
            },
            sealed_rule: t.path("sealed_rule")?,
            voice_call_url: t.str("voice_call_url")?,
            tap_hold: match t.str("tap_hold")? {
                Some(s) => crate::core::when::eta_seconds(&s)
                    .filter(|x| *x > 0.0)
                    .map(std::time::Duration::from_secs_f64)
                    .ok_or_else(|| Error::Config(format!("key `tap_hold`: expected a time above 0 such as \"10m\", got {s:?}")))?,
                // fallback: optional config key: absent means its documented default
                None => std::time::Duration::from_secs(600),
            },
            stop_grace: match t.str("stop_grace")? {
                Some(s) => crate::core::when::eta_seconds(&s)
                    .filter(|x| *x > 0.0 && *x <= STOP_GRACE_MAX_S)
                    .map(std::time::Duration::from_secs_f64)
                    .ok_or_else(|| Error::Config(format!("key `stop_grace`: expected a time above 0 and at most {STOP_GRACE_MAX_S} s, such as \"20s\", got {s:?}")))?,
                // fallback: optional config key: absent means its documented default
                None => std::time::Duration::from_secs(STOP_GRACE_DEFAULT_S),
            },
            vpn: vpn_table(&table, file_name, &home, env)?,
            link_lost_for: match t.str("link_lost_for")? {
                Some(s) => crate::core::when::eta_seconds(&s)
                    .filter(|x| *x > 0.0)
                    .map(|x| LinkLostFor { limit: std::time::Duration::from_secs_f64(x), text: s.clone() })
                    .ok_or_else(|| Error::Config(format!("key `link_lost_for`: expected a time above 0 such as \"12h\", got {s:?}")))?,
                // fallback: optional config key: absent means its documented default
                None => LinkLostFor { limit: std::time::Duration::from_secs(12 * 3600), text: "12h".into() },
            },
            handover_retry: match env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, "JOBRS_TEST_HANDOVER_RETRY")) {
                Some(s) => s.parse().ok().and_then(|x| std::time::Duration::try_from_secs_f64(x).ok()).ok_or_else(|| Error::Config(format!("JOBRS_TEST_HANDOVER_RETRY: not a number of seconds: {s:?}")))?, // fallback: an unreadable number is the error
                // fallback: the documented delay unless a test shortens it
                None => crate::run::handover::RETRY_AFTER,
            },
            link_retry: match env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, "JOBRS_TEST_LINK_RETRY")) {
                Some(s) => s.parse().ok().and_then(|x| std::time::Duration::try_from_secs_f64(x).ok()).ok_or_else(|| Error::Config(format!("JOBRS_TEST_LINK_RETRY: not a number of seconds: {s:?}")))?, // fallback: an unreadable number is the error
                // fallback: the VPN check's period unless a test shortens it
                None => std::time::Duration::from_secs_f64(crate::web::vpn::EVERY_S),
            },
            link_reach: match env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, "JOBRS_TEST_LINK_REACH")) {
                Some(s) => s.parse().ok().and_then(|x| std::time::Duration::try_from_secs_f64(x).ok()).ok_or_else(|| Error::Config(format!("JOBRS_TEST_LINK_REACH: not a number of seconds: {s:?}")))?, // fallback: an unreadable number is the error
                // fallback: the connect limit and the machine's start, unless a test shortens it
                None => std::time::Duration::from_secs(crate::run::on::CONNECT_TIMEOUT_S + 30),
            },
            link_start: match env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, "JOBRS_TEST_LINK_START")) {
                Some(s) => s.parse().ok().and_then(|x| std::time::Duration::try_from_secs_f64(x).ok()).ok_or_else(|| Error::Config(format!("JOBRS_TEST_LINK_START: not a number of seconds: {s:?}")))?, // fallback: an unreadable number is the error
                // fallback: the fixed bound, unless a test shortens it
                None => crate::run::linklost::START_UNKNOWN_FOR,
            },
            ssh_alive: {
                let d = crate::run::on::SshAlive::default();
                crate::run::on::SshAlive {
                    // fallback: optional config keys: absent means the documented default (15 s, 8 probes)
                    interval_s: t.u32("ssh_alive_interval", 1, 3600)?.unwrap_or(d.interval_s),
                    // fallback: optional config key: absent means the documented default of 8 probes
                    count: t.u32("ssh_alive_count", 1, 1000)?.unwrap_or(d.count),
                }
            },
            vpn_warn_before: match t.str("vpn_warn_before")? {
                Some(s) => crate::core::when::eta_seconds(&s)
                    .filter(|x| *x > 0.0)
                    .map(std::time::Duration::from_secs_f64)
                    .ok_or_else(|| Error::Config(format!("key `vpn_warn_before`: expected a time above 0 such as \"30m\", got {s:?}")))?,
                // fallback: optional config key: absent means its documented default
                None => std::time::Duration::from_secs(1800),
            },
            gpu_idle: GpuIdleRule {
                after: match t.str("gpu_idle_after")? {
                    Some(s) => crate::core::when::eta_seconds(&s)
                        .filter(|x| *x > 0.0)
                        .map(std::time::Duration::from_secs_f64)
                        .ok_or_else(|| Error::Config(format!("key `gpu_idle_after`: expected a time above 0 such as \"10m\", got {s:?}")))?,
                    // fallback: optional config key: absent means its documented default
                    None => std::time::Duration::from_secs(600),
                },
                // fallback: optional config key: absent means its documented default
                under: Percent(t.u32("gpu_idle_under_pct", 1, 100)?.unwrap_or(10) as u8),
            },
            gpu_auto_cpu_max: gpu_table(&table, file_name)?,
            slots: slots_table(&table, &home, file_name)?,
            autoon_reasons: autoon_table(&table, file_name)?,
            // fallback: optional config key: absent means its documented default (on)
            backfill: t.bool("backfill")?.unwrap_or(true),
            // fallback: optional config key: absent means its documented default (on)
            reserve_from_history: t.bool("reserve_from_history")?.unwrap_or(true),
            // fallback: optional config key: absent means its documented default
            mem_log_days: t.u32("mem_log_days", 1, 3650)?.unwrap_or(30),
            // fallback: optional config key: absent means its documented default
            mem_log_mb: t.u32("mem_log_mb", 1, 1000)?.unwrap_or(5),
            // fallback: optional config key: absent means its documented default (the spoken yes is enough)
            voice_acts_need_tap: t.bool("voice_acts_need_tap")?.unwrap_or(false),
            // fallback: optional config key: absent means its documented default (a proposed session starts by itself)
            session_needs_go: t.bool("session_needs_go")?.unwrap_or(false),
            // fallback: optional config key: absent means its documented default
            session_auto_per_hour: t.u32("session_auto_per_hour", 0, u32::MAX)?.unwrap_or(4),
            // fallback: optional config key: absent means its documented default
            apps_dir: t.path("apps_dir")?.unwrap_or_else(|| home.join(".local/share/job-rs/apps")),
            apps_json: t.path("apps_json")?,
            app_previews_dir: match t.path("app_previews_dir")? {
                Some(p) => p,
                // fallback: optional config key: absent means its documented default
                None => absolute(t.path("state_dir")?.unwrap_or_else(|| xdg_state.join("job")), "state_dir")?.join("app-previews"),
            },
            app_previews_cmd: t.str("app_previews_cmd")?,
            project_labels: text_table(&table, "project_labels", file_name)?,
            project_aliases: text_table(&table, "project_aliases", file_name)?,
            // fallback: optional config key: absent means no machine is banned
            never_on: t.strs("never_on")?.unwrap_or_default(),
            command_never: t.strs("command_never")?.unwrap_or_default(), // fallback: unset, no address is refused
            scratch_roots: t.paths("scratch_roots")?.unwrap_or_default(), // fallback: unset, no folder gets the scratch rule
            // fallback: optional config key: absent means no cluster
            cluster_nodes: t.strs("cluster_nodes")?.unwrap_or_default(),
            // fallback: optional config key: absent means its documented default
            cluster_label: t.str("cluster_label")?.unwrap_or_else(|| "CLUSTER".into()),
            // fallback: optional config key: absent means its documented default
            coordinator_session: t.str("coordinator_session")?.unwrap_or_else(|| "Coordinator".into()),
        })
    }

    /// The state folder as a [`State`].
    pub fn state(&self) -> State {
        State::new(&self.state_dir)
    }

    /// The jobs memory cap in bytes: `mem_cap` if set, else 75 % of RAM (`MemTotal`). Unreadable RAM is an error.
    pub fn mem_cap(&self) -> Result<u64> {
        match self.mem_cap_set {
            Some(b) => Ok(b),
            None => Ok(mem_total_bytes()? / 4 * 3),
        }
    }
}

const DENY_READ: [&str; 9] = ["*sealed*", "*heldout*", "*held_out*", "*held-out*", "*unblind*", ".env*", "*.pem", "*.key", "*credentials*"];

struct LoopTable {
    models: Vec<String>,
    challenger: String,
    concerns: Option<PathBuf>,
    deny_read: Vec<String>,
    day_calls: u32,
}

/// `[loop]`: `models`, `challenger`, `concerns`, `deny_read`, `day_calls`; any other key, or a value of the wrong kind, is an error naming it.
fn loop_table(table: &toml::Table, home: &Path, file_name: &str) -> Result<LoopTable> {
    let bad = |m: &str| Error::Config(format!("[loop] in {file_name}: {m}"));
    let owned = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut t = LoopTable { models: owned(&["fable", "opus"]), challenger: "opus".into(), concerns: None, deny_read: owned(&DENY_READ), day_calls: 150 };
    let Some(v) = table.get("loop") else { return Ok(t) };
    for (k, v) in v.as_table().ok_or_else(|| bad("must be a table"))? {
        // fallback: a value that is not a list of texts is reported as an error below
        let list: Option<Vec<String>> = v.as_array().and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect());
        // fallback: an empty or ill-typed list is refused with its key
        let list = || list.clone().filter(|l| !l.is_empty()).ok_or_else(|| bad(&format!("`{k}` must be a non-empty list of texts")));
        match k.as_str() {
            "models" => t.models = list()?,
            "deny_read" => t.deny_read = list()?,
            // fallback: a value that is no whole number is an error here
            "day_calls" => t.day_calls = v.as_integer().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| bad("`day_calls` must be a whole number, 0 or more"))?,
            "challenger" => t.challenger = v.as_str().ok_or_else(|| bad("`challenger` must be a model name"))?.to_string(),
            "concerns" => t.concerns = Some(absolute(expand(v.as_str().ok_or_else(|| bad("`concerns` must be a path"))?, home, "loop.concerns")?, "loop.concerns")?),
            other => return Err(bad(&format!("unknown key `{other}`"))),
        }
    }
    Ok(t)
}

/// `view_devices`: a list of IP addresses.
fn device_list(v: &toml::Value) -> std::result::Result<Vec<std::net::IpAddr>, String> {
    let wrong = || format!("`view_devices` must be a list of IP addresses, such as [\"100.64.0.7\"], got {v}");
    let list = v.as_array().ok_or_else(wrong)?;
    // fallback: an entry that is no text or no address refuses the whole list
    list.iter().map(|a| a.as_str().and_then(|a| a.parse::<std::net::IpAddr>().ok()).map(|a| a.to_canonical()).ok_or_else(wrong)).collect()
}

/// `[vpn]`: `process`, `interface`, `limit`, `signin_url` (or `JOB_VPN_SIGNIN_URL`, which wins), `reconnect_cmd` (or
/// `JOB_VPN_RECONNECT_CMD`, which wins) with `reconnect_token_file`, `view_cmd` with `view_host`, `view_login` and
/// `view_devices`; any other key, a value of the
/// wrong kind, or neither of the first two, is an error.
fn vpn_table(table: &toml::Table, file_name: &str, home: &Path, env: EnvFn) -> Result<Option<VpnConfig>> {
    let bad = |m: &str| Error::Config(format!("[vpn] in {file_name}: {m}"));
    let from_env = env_nonempty(env, "JOB_VPN_SIGNIN_URL").map(|s| SigninUrl::parse(&s, "env JOB_VPN_SIGNIN_URL")).transpose()?;
    let Some(v) = table.get("vpn") else { return Ok(None) };
    let mut c = VpnConfig { process: None, interface: None, limit_s: None, signin_url: None, reconnect: None, view: None };
    let (mut cmd, mut token_file) = (None, None);
    let (mut view_cmd, mut view_host, mut view_login, mut view_devices) = (None, None, None, None);
    for (k, v) in v.as_table().ok_or_else(|| bad("must be a table"))? {
        if k == "view_devices" {
            view_devices = Some(device_list(v).map_err(|m| bad(&m))?);
            continue;
        }
        // fallback: a value that is no text, or an empty one, is refused with its key
        let text = v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(&format!("`{k}` must be a non-empty text")));
        match k.as_str() {
            "process" => c.process = Some(text?.to_string()),
            "interface" => c.interface = Some(text?.to_string()),
            "limit" => c.limit_s = Some(crate::core::when::eta_seconds(text?).filter(|s| *s > 0.0).ok_or_else(|| bad("`limit` must be a time such as \"12h\" or \"11h30m\""))?),
            "signin_url" => c.signin_url = Some(SigninUrl::parse(text?, file_name)?),
            "reconnect_cmd" => cmd = Some((text?.to_string(), file_name)),
            "reconnect_token_file" => token_file = Some(text?.to_string()),
            "view_cmd" => view_cmd = Some(text?.to_string()),
            "view_host" => view_host = Some(text?.to_string()),
            "view_login" => view_login = Some(text?.to_string()),
            other => return Err(bad(&format!("unknown key `{other}`"))),
        }
    }
    c.signin_url = from_env.or(c.signin_url);
    if let Some(s) = env_nonempty(env, "JOB_VPN_RECONNECT_CMD") {
        cmd = Some((s, "env JOB_VPN_RECONNECT_CMD"));
    }
    c.reconnect = match (cmd, token_file) {
        (None, None) => None,
        (Some((cmd, source)), Some(token)) => Some(reconnect_keys(&cmd, source, &token, file_name, home)?),
        (Some(_), None) => return Err(bad("`reconnect_cmd` needs `reconnect_token_file`")),
        (None, Some(_)) => return Err(bad("`reconnect_token_file` is set but `reconnect_cmd` is not")),
    };
    c.view = match (view_cmd, view_host) {
        (None, None) if view_login.is_none() && view_devices.is_none() => None,
        (None, None) => return Err(bad("`view_login` or `view_devices` is set but `view_cmd` is not")),
        (Some(cmd), Some(host)) => {
            let login = view_login.ok_or_else(|| bad("`view_cmd` needs `view_login`, your login on the private network"))?;
            // fallback: no list is kept as an empty one, which refuses every view and says so
            let who = (login, view_devices.unwrap_or_default());
            Some(view_keys(&cmd, &host, who, c.reconnect.as_ref(), file_name, home, env)?)
        }
        (Some(_), None) => return Err(bad("`view_cmd` needs `view_host`, the private network address of the dashboard")),
        (None, Some(_)) => return Err(bad("`view_host` is set but `view_cmd` is not")),
    };
    if c.process.is_none() && c.interface.is_none() {
        return Err(bad("needs `process` or `interface`"));
    }
    Ok(Some(c))
}

/// Does a value that names no file read as a program with arguments: a later word that is an option, text after `.exe`, or a
/// leading part that is a file?
fn has_arguments(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    s.split_whitespace().skip(1).any(|w| w.starts_with('-'))
        || low.match_indices(".exe").any(|(i, m)| low[i + m.len()..].starts_with(char::is_whitespace))
        || s.match_indices(char::is_whitespace).any(|(i, _)| Path::new(&s[..i]).is_file())
}

/// The helper's path and the token file: both absolute (`~` is the home folder). The whole helper value is the path; one that is
/// relative, a folder or reads as having arguments is refused. A file that is not there is not refused here: one optional button
/// must not stop every `job` command.
fn reconnect_keys(cmd: &str, source: &str, token_file: &str, file_name: &str, home: &Path) -> Result<ReconnectConfig> {
    let what = format!("[vpn] reconnect_cmd ({source})");
    let exe = expand(cmd, home, &what)?;
    if !exe.is_absolute() || exe.is_dir() || (!exe.is_file() && has_arguments(cmd)) {
        return Err(Error::Config(format!("{what} must be the full path of a program, with no arguments, got {cmd:?}")));
    }
    let what = format!("[vpn] reconnect_token_file ({file_name})");
    let token = expand(token_file, home, &what)?;
    if !token.is_absolute() {
        return Err(Error::Config(format!("{what} must be a full path, got {token_file:?}")));
    }
    Ok(ReconnectConfig { cmd: exe, token_file: token })
}

fn view_keys(cmd: &str, host: &str, (login, devices): (String, Vec<std::net::IpAddr>), reconnect: Option<&ReconnectConfig>, file_name: &str, home: &Path, env: EnvFn) -> Result<ViewConfig> {
    let bad = |m: String| Error::Config(format!("[vpn] in {file_name}: {m}"));
    let reconnect = reconnect.ok_or_else(|| bad("`view_cmd` needs `reconnect_cmd`: a view is open only during a run it started".into()))?;
    let what = format!("[vpn] view_cmd ({file_name})");
    let exe = expand(cmd, home, &what)?;
    if !exe.is_absolute() || exe.is_dir() || (!exe.is_file() && has_arguments(cmd)) {
        return Err(Error::Config(format!("{what} must be the full path of a program, with no arguments, got {cmd:?}")));
    }
    let name = crate::web::http::host_name(host);
    if !name.ends_with(".ts.net") {
        return Err(bad(format!("`view_host` must be the dashboard's name on the private network (NAME.ts.net[:PORT]), got {host:?}")));
    }
    let limit = |key: &str, default: u64| match env_nonempty(env, "JOBRS_TEST_UNITS").and_then(|_| env_nonempty(env, key)) {
        // fallback: an unreadable number is the error
        Some(s) => s.parse().ok().and_then(|x| std::time::Duration::try_from_secs_f64(x).ok()).ok_or_else(|| Error::Config(format!("{key}: not a number of seconds: {s:?}"))),
        None => Ok(std::time::Duration::from_secs(default)),
    };
    let dir = reconnect.token_file.parent().ok_or_else(|| bad("`reconnect_token_file` has no folder".into()))?;
    Ok(ViewConfig { cmd: exe, token_file: dir.join("vpn-view-token"), host: host.to_string(), login, devices, limit: limit("JOBRS_TEST_VIEW_LIMIT_S", 600)?, idle: limit("JOBRS_TEST_VIEW_IDLE_S", 30)? })
}

/// `[slots.NAME]`: `count` (1 or more) and optionally `paths`, that many folders. Anything else is an error naming it.
fn slots_table(table: &toml::Table, home: &Path, file_name: &str) -> Result<Slots> {
    let mut slots = Slots::new();
    let Some(v) = table.get("slots") else { return Ok(slots) };
    for (name, v) in v.as_table().ok_or_else(|| Error::Config(format!("slots in {file_name} must be tables [slots.NAME]")))? {
        let bad = |m: &str| Error::Config(format!("[slots.{name}] in {file_name}: {m}"));
        let slot = SlotName::parse(name).map_err(|e| bad(&e.to_string()))?;
        if let Some(other) = slots.keys().find(|k| k.env_var() == slot.env_var()) {
            return Err(bad(&format!("gives the same variable {} as [slots.{other}]", slot.env_var())));
        }
        let (mut count, mut paths) = (None, vec![]);
        for (k, v) in v.as_table().ok_or_else(|| bad("must be a table"))? {
            match k.as_str() {
                // fallback: a count that is no positive whole number is refused with its key
                "count" => count = Some(v.as_integer().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0).ok_or_else(|| bad("`count` must be a whole number, 1 or more"))?),
                "paths" => {
                    // fallback: an ill-typed list is refused with its key
                    let list: Option<Vec<&str>> = v.as_array().and_then(|a| a.iter().map(toml::Value::as_str).collect());
                    let list = list.filter(|l| !l.is_empty()).ok_or_else(|| bad("`paths` must be a non-empty list of folders"))?;
                    paths = list.into_iter().map(|p| expand(p, home, &format!("slots.{name}.paths"))).collect::<Result<_>>()?;
                }
                other => return Err(bad(&format!("unknown key `{other}`"))),
            }
        }
        let count = count.ok_or_else(|| bad("needs `count`"))?;
        if !paths.is_empty() && paths.len() != count as usize {
            return Err(bad(&format!("`paths` has {} folders for count = {count}", paths.len())));
        }
        slots.insert(slot, SlotDef { count, paths });
    }
    Ok(slots)
}

/// `[autoon]`: `reasons = true|false` (default true); any other key, or a value of the wrong kind, is an error.
fn autoon_table(table: &toml::Table, file_name: &str) -> Result<bool> {
    let bad = |m: &str| Error::Config(format!("[autoon] in {file_name}: {m}"));
    let mut reasons = true;
    let Some(v) = table.get("autoon") else { return Ok(reasons) };
    for (k, v) in v.as_table().ok_or_else(|| bad("must be a table"))? {
        match k.as_str() {
            "reasons" => reasons = v.as_bool().ok_or_else(|| bad("`reasons` must be true or false"))?,
            other => return Err(bad(&format!("unknown key `{other}`"))),
        }
    }
    Ok(reasons)
}

/// `[gpu]`: `auto_start_max_cpu_mem = "12G"`; any other key, or a value that is no size with a unit, is an error.
fn gpu_table(table: &toml::Table, file_name: &str) -> Result<CpuMemMax> {
    let bad = |m: String| Error::Config(format!("[gpu] in {file_name}: {m}"));
    let mut max = CPU_MEM_MAX_DEFAULT;
    let Some(v) = table.get("gpu") else { return Ok(max) };
    for (k, v) in v.as_table().ok_or_else(|| bad("must be a table".into()))? {
        match k.as_str() {
            "auto_start_max_cpu_mem" => {
                let s = v.as_str().ok_or_else(|| bad("`auto_start_max_cpu_mem` must be a size like \"12G\"".into()))?;
                max = CpuMemMax(typed_size("auto_start_max_cpu_mem", s).map_err(|e| bad(e.to_string()))?);
            }
            other => return Err(bad(format!("unknown key `{other}`"))),
        }
    }
    Ok(max)
}

/// A table of text values (`[project_labels]`, `[project_aliases]`) in file order; absent means empty, anything else is an error naming the key.
fn text_table(table: &toml::Table, key: &str, file_name: &str) -> Result<Vec<(String, String)>> {
    let Some(v) = table.get(key) else { return Ok(vec![]) };
    let bad = || Error::Config(format!("{key} in {file_name} must be a table of text values"));
    v.as_table().ok_or_else(bad)?.iter().map(|(k, l)| l.as_str().map(|l| (k.clone(), l.to_string())).ok_or_else(bad)).collect()
}

/// Total memory of this machine in bytes (macOS: `hw.memsize`).
#[cfg(not(target_os = "linux"))]
pub fn mem_total_bytes() -> Result<u64> {
    crate::run::platform::mem_avail_total().map(|(_, total)| total)
}

/// `MemTotal` of this machine in bytes.
#[cfg(target_os = "linux")]
pub fn mem_total_bytes() -> Result<u64> {
    let p = Path::new("/proc/meminfo");
    let text = std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?;
    let kb = text
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|r| r.trim().strip_suffix("kB"))
        .ok_or_else(|| Error::Other("/proc/meminfo has no readable MemTotal line; set `mem_cap`".into()))?
        .trim()
        .parse::<u64>()
        .map_err(|e| Error::Other(format!("/proc/meminfo MemTotal is not a number ({e}); set `mem_cap`")))?;
    Ok(kb * 1024)
}

struct Typed<'a> {
    raw: HashMap<&'a str, (Raw, String)>,
    home: &'a Path,
}

impl Typed<'_> {
    fn bad(key: &str, src: &str, want: &str, got: impl std::fmt::Display) -> Error {
        Error::Config(format!("key `{key}` ({src}): expected {want}, got {got}"))
    }

    fn string(&self, key: &str) -> Result<Option<(String, &str)>> {
        match self.raw.get(key) {
            None => Ok(None),
            Some((Raw::Env(s), src)) => Ok(Some((s.clone(), src))),
            Some((Raw::Toml(toml::Value::String(s)), src)) => Ok(Some((s.clone(), src))),
            Some((Raw::Toml(v), src)) => Err(Self::bad(key, src, "a string", v)),
        }
    }

    fn str(&self, key: &str) -> Result<Option<String>> {
        Ok(self.string(key)?.map(|(s, _)| s))
    }

    fn path(&self, key: &str) -> Result<Option<PathBuf>> {
        match self.string(key)? {
            None => Ok(None),
            Some((s, src)) => expand(&s, self.home, &format!("key `{key}` ({src})")).map(Some),
        }
    }

    /// `true` or `false`; from the environment, those words.
    fn bool(&self, key: &str) -> Result<Option<bool>> {
        match self.raw.get(key) {
            None => Ok(None),
            Some((Raw::Toml(toml::Value::Boolean(b)), _)) => Ok(Some(*b)),
            Some((Raw::Toml(v), src)) => Err(Self::bad(key, src, "true or false", v)),
            Some((Raw::Env(s), src)) => s.parse().map(Some).map_err(|_| Self::bad(key, src, "true or false", s)),
        }
    }

    /// A list of strings; from the environment, comma separated.
    fn strs(&self, key: &str) -> Result<Option<Vec<String>>> {
        match self.raw.get(key) {
            None => Ok(None),
            Some((Raw::Env(s), _)) => Ok(Some(s.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).map(String::from).collect())),
            Some((Raw::Toml(toml::Value::Array(a)), src)) => {
                let v: Option<Vec<String>> = a.iter().map(|x| x.as_str().map(String::from)).collect();
                v.map(Some).ok_or_else(|| Self::bad(key, src, "a list of strings", toml::Value::Array(a.clone())))
            }
            Some((Raw::Toml(v), src)) => Err(Self::bad(key, src, "a list of strings", v)),
        }
    }

    fn paths(&self, key: &str) -> Result<Option<Vec<PathBuf>>> {
        let expand_all = |items: Vec<String>, src: &str| -> Result<Vec<PathBuf>> {
            items.iter().map(|s| expand(s, self.home, &format!("key `{key}` ({src})"))).collect()
        };
        match self.raw.get(key) {
            None => Ok(None),
            Some((Raw::Env(s), src)) => {
                let v = s.split(':').filter(|p| !p.is_empty()).map(String::from).collect();
                Ok(Some(expand_all(v, src)?))
            }
            Some((Raw::Toml(toml::Value::Array(a)), src)) => {
                let v: Option<Vec<String>> = a.iter().map(|x| x.as_str().map(String::from)).collect();
                let v = v.ok_or_else(|| Self::bad(key, src, "a list of strings", toml::Value::Array(a.clone())))?;
                Ok(Some(expand_all(v, src)?))
            }
            Some((Raw::Toml(v), src)) => Err(Self::bad(key, src, "a list of strings", v)),
        }
    }

    fn u32(&self, key: &str, lo: u32, hi: u32) -> Result<Option<u32>> {
        let n: i128 = match self.raw.get(key) {
            None => return Ok(None),
            Some((Raw::Env(s), src)) => s.trim().parse().map_err(|_| Self::bad(key, src, "an integer", format!("{s:?}")))?,
            Some((Raw::Toml(toml::Value::Integer(i)), _)) => i128::from(*i),
            Some((Raw::Toml(v), src)) => return Err(Self::bad(key, src, "an integer", v)),
        };
        let src = &self.raw[key].1;
        if n < i128::from(lo) || n > i128::from(hi) {
            return Err(Self::bad(key, src, &format!("an integer from {lo} to {hi}"), n));
        }
        Ok(Some(n as u32))
    }

    /// The text of a size as typed; a TOML integer reads as its digits.
    fn size_text(&self, key: &str) -> Result<Option<(String, &str)>> {
        match self.raw.get(key) {
            None => Ok(None),
            Some((Raw::Env(s), src)) => Ok(Some((s.clone(), src))),
            Some((Raw::Toml(toml::Value::String(s)), src)) => Ok(Some((s.clone(), src))),
            Some((Raw::Toml(toml::Value::Integer(i)), src)) if *i >= 0 => Ok(Some((i.to_string(), src))),
            Some((Raw::Toml(toml::Value::Integer(i)), src)) => Err(Self::bad(key, src, "bytes, not negative", i)),
            Some((Raw::Toml(v), src)) => Err(Self::bad(key, src, "a size like 12G", v)),
        }
    }

    /// The error of a size that was refused: a forgotten unit says so, other text is not a size.
    fn bad_size(key: &str, src: &str, s: &str, e: Error) -> Error {
        match parse_size(s) {
            Ok(_) => Error::Config(format!("key `{key}` ({src}): {e}")),
            // fallback: none taken: text that is no size is refused too
            Err(_) => Self::bad(key, src, "a size like 12G", format!("{s:?}")),
        }
    }

    fn size(&self, key: &str) -> Result<Option<u64>> {
        let Some((s, src)) = self.size_text(key)? else { return Ok(None) };
        typed_size(key, &s).map(Some).map_err(|e| Self::bad_size(key, src, &s, e))
    }

    fn floor(&self, key: &str) -> Result<Option<DiskFloor>> {
        let Some((s, src)) = self.size_text(key)? else { return Ok(None) };
        DiskFloor::parse(&s).map(Some).map_err(|e| Self::bad_size(key, src, &s, e))
    }

    fn warn(&self, key: &str) -> Result<Option<DiskWarn>> {
        let Some((s, src)) = self.size_text(key)? else { return Ok(None) };
        DiskWarn::parse(&s).map(Some).map_err(|e| Self::bad_size(key, src, &s, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(file: Option<&str>, vars: &[(&str, &str)]) -> Result<Config> {
        let m: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::parse(file, "test.toml", &|k| m.get(k).cloned())
    }

    const HOME: (&str, &str) = ("HOME", "/h");

    #[test]
    fn the_disk_warning_line_is_55g_unless_set_and_must_be_above_the_floor() {
        assert_eq!(cfg(None, &[HOME]).unwrap().disk_warn.bytes(), 59_055_800_320);
        assert_eq!(cfg(Some("disk_warn = \"0\""), &[HOME]).unwrap().disk_warn.bytes(), 0);
        assert_eq!(cfg(Some("disk_warn = \"20G\""), &[HOME]).unwrap().disk_warn.bytes(), 21_474_836_480);
        let e = cfg(Some("disk_warn = 55"), &[HOME]).unwrap_err().to_string();
        assert!(e.contains("key `disk_warn` (test.toml): disk_warn 55 is 55 bytes; write a unit, for example disk_warn 55G"), "{e}");
        for (file, warn, floor) in [("disk_warn = \"10G\"", "10.0G", "15.0G"), ("disk_warn = \"15G\"", "15.0G", "15.0G"), ("disk_floor = \"60G\"", "55.0G", "60.0G")] {
            let e = cfg(Some(file), &[HOME]).unwrap_err().to_string();
            assert!(e.contains(&format!("disk_warn {warn} is not above disk_floor {floor}")), "{file}: {e}");
        }
        assert!(cfg(Some("disk_floor = \"60G\"\ndisk_warn = \"0\""), &[HOME]).is_ok());
    }

    #[test]
    fn a_relative_state_dir_becomes_absolute() {
        // Review finding: a relative JOBS_STATE reached the unit unchanged and named another folder there.
        let c = cfg(None, &[HOME, ("JOBS_STATE", "relstate")]).unwrap();
        assert_eq!(c.state_dir, std::env::current_dir().unwrap().join("relstate"));
        let c = cfg(Some("state_dir = \"also/rel\""), &[HOME]).unwrap();
        assert!(c.state_dir.is_absolute() && c.state_dir.ends_with("also/rel"));
    }

    #[test]
    fn every_set_config_variable_goes_to_the_unit() {
        // Review finding: only JOB_CONFIG and JOBS_STATE reached the runner, so it applied other limits than the caller.
        let m: HashMap<String, String> = [("HOME", "/h"), ("JOBS_MEM_CAP", "300M"), ("JOB_PROJECT_ROOTS", "/a:rel/b"), ("JOB_PORT", ""), ("JOBS_STATE", "/s"), ("PATH", "/bin")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let got = env_overrides(&|k| m.get(k).cloned()).unwrap();
        let cwd = std::env::current_dir().unwrap().display().to_string();
        assert_eq!(got, [("JOBS_MEM_CAP".to_string(), "300M".to_string()), ("JOB_PROJECT_ROOTS".to_string(), format!("/a:{cwd}/rel/b"))]);
    }

    #[test]
    fn defaults() {
        let c = cfg(None, &[HOME]).unwrap();
        assert_eq!(c.state_dir, Path::new("/h/.local/state/job"));
        assert_eq!((c.host.as_str(), c.port, c.reserve_threads, c.backups_keep), ("127.0.0.1", 8765, 2, 14));
        assert_eq!(c.mem_cap_set, None);
        assert_eq!(c.project_roots, [PathBuf::from("/h/Code")]);
        assert_eq!(c.opt_root, Path::new("/h/opt"));
        assert_eq!(c.roster, Path::new("/h/.claude/roster.md"));
        assert_eq!(c.away_file, Path::new("/h/.claude/away-mode.md"));
        assert_eq!(c.backups_dir, Path::new("/h/.local/state/job-backups"));
        assert_eq!(c.claude_cmd, "claude");
        assert!(!c.claude_cmd_set && !c.claude_homes_set);
        assert!(c.win_code.is_none() && c.bugs_ledger_cmd.is_none() && c.python_cli.is_none());
    }

    #[test]
    fn xdg_state_home_moves_the_default_state_dir() {
        let c = cfg(None, &[HOME, ("XDG_STATE_HOME", "/x/state")]).unwrap();
        assert_eq!(c.state_dir, Path::new("/x/state/job"));
    }

    #[test]
    fn file_values_and_tilde() {
        let c = cfg(
            Some("state_dir = \"~/s\"\nport = 9000\nmem_cap = \"12G\"\nproject_roots = [\"~/A\", \"/b\"]\nclaude_cmd = \"c\"\n"),
            &[HOME],
        )
        .unwrap();
        assert_eq!(c.state_dir, Path::new("/h/s"));
        assert_eq!(c.port, 9000);
        assert_eq!(c.mem_cap_set, Some(12 * 1024 * 1024 * 1024));
        assert_eq!(c.mem_cap().unwrap(), 12_884_901_888);
        assert_eq!(c.project_roots, [PathBuf::from("/h/A"), PathBuf::from("/b")]);
        assert_eq!(c.claude_cmd, "c");
        assert!(c.claude_cmd_set);
    }

    #[test]
    fn env_beats_file() {
        let c = cfg(Some("port = 9000\nstate_dir = \"/file\""), &[HOME, ("JOB_PORT", "9100"), ("JOBS_STATE", "/env/s")]).unwrap();
        assert_eq!((c.port, c.state_dir.as_path()), (9100, Path::new("/env/s")));
    }

    #[test]
    fn empty_env_is_unset() {
        let c = cfg(Some("port = 9000"), &[HOME, ("JOB_PORT", "")]).unwrap();
        assert_eq!(c.port, 9000);
    }

    #[test]
    fn env_lists_are_colon_separated() {
        let c = cfg(None, &[HOME, ("JOB_PROJECT_ROOTS", "~/A::/b:")]).unwrap();
        assert_eq!(c.project_roots, [PathBuf::from("/h/A"), PathBuf::from("/b")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mem_cap_default_is_three_quarters_of_ram() {
        let c = cfg(None, &[HOME]).unwrap();
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap();
        let kb: u64 = meminfo.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        assert_eq!(c.mem_cap().unwrap(), kb * 1024 / 4 * 3);
    }

    #[test]
    fn unknown_key_names_the_key() {
        let e = cfg(Some("prot = 1"), &[HOME]).unwrap_err().to_string();
        assert!(e.contains("unknown key `prot`") && e.contains("test.toml"), "{e}");
    }

    #[test]
    fn bad_values_name_the_key_and_the_source() {
        type Case<'a> = (Option<&'a str>, &'a [(&'a str, &'a str)], &'a str);
        let cases: [Case; 8] = [
            (Some("port = \"x\""), &[HOME], "key `port` (test.toml)"),
            (Some("port = 70000"), &[HOME], "key `port`"),
            (Some("port = 0"), &[HOME], "key `port`"),
            (None, &[HOME, ("JOB_PORT", "abc")], "key `port` (env JOB_PORT)"),
            (Some("mem_cap = \"lots\""), &[HOME], "key `mem_cap`"),
            (Some("reserve_threads = -1"), &[HOME], "key `reserve_threads`"),
            (Some("project_roots = \"x\""), &[HOME], "key `project_roots`"),
            (Some("state_dir = \"~bob/s\""), &[HOME], "key `state_dir`"),
        ];
        for (file, vars, want) in cases {
            let e = cfg(file, vars).unwrap_err().to_string();
            assert!(e.contains(want), "{file:?} {vars:?}: {e}");
        }
    }

    #[test]
    fn a_memory_cap_without_a_unit_is_refused_with_the_cause() {
        for file in ["mem_cap = \"12\"", "mem_cap = 12"] {
            let e = cfg(Some(file), &[HOME]).expect_err(file).to_string();
            assert!(e.contains("key `mem_cap` (test.toml)") && e.contains("mem_cap 12 is 12 bytes; write a unit, for example mem_cap 12G"), "{file}: {e}");
        }
        assert_eq!(cfg(Some("mem_cap = 16777216"), &[HOME]).unwrap().mem_cap_set, Some(16_777_216));
    }

    #[test]
    fn the_disk_floor_is_15g_unless_set_and_a_bare_number_is_refused() {
        assert_eq!(cfg(None, &[HOME]).unwrap().disk_floor.bytes(), 16_106_127_360);
        for file in ["disk_floor = \"0\"", "disk_floor = 0"] {
            assert_eq!(cfg(Some(file), &[HOME]).unwrap().disk_floor.bytes(), 0, "{file}");
        }
        assert_eq!(cfg(Some("disk_floor = \"2G\""), &[HOME]).unwrap().disk_floor.bytes(), 2_147_483_648);
        for file in ["disk_floor = \"15\"", "disk_floor = 15"] {
            let e = cfg(Some(file), &[HOME]).expect_err(file).to_string();
            assert!(e.contains("key `disk_floor` (test.toml): disk_floor 15 is 15 bytes; write a unit, for example disk_floor 15G"), "{file}: {e}");
        }
        assert!(cfg(None, &[HOME, ("JOB_DISK_FLOOR", "lots")]).unwrap_err().to_string().contains("key `disk_floor` (env JOB_DISK_FLOOR)"));
    }

    #[test]
    fn broken_toml_and_missing_home_are_errors() {
        assert!(cfg(Some("port = "), &[HOME]).unwrap_err().to_string().contains("test.toml"));
        assert!(cfg(None, &[]).unwrap_err().to_string().contains("HOME"));
    }

    #[test]
    fn config_path_order() {
        let p = |vars: &[(&str, &str)]| {
            let m: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            config_path(&|k| m.get(k).cloned()).unwrap()
        };
        assert_eq!(p(&[HOME]), Path::new("/h/.config/job/config.toml"));
        assert_eq!(p(&[HOME, ("XDG_CONFIG_HOME", "/x")]), Path::new("/x/job/config.toml"));
        assert_eq!(p(&[HOME, ("XDG_CONFIG_HOME", "/x"), ("JOB_CONFIG", "~/c.toml")]), Path::new("/h/c.toml"));
    }

    fn set_days_mb(file: Option<&str>) -> (u32, u32) {
        let c = cfg(file, &[HOME]).unwrap();
        (c.mem_log_days, c.mem_log_mb)
    }

    #[test]
    fn every_key_is_in_the_table_and_the_struct_default_parses() {
        // Each key of the design table can be set from the file with a value of its kind.
        let file = "state_dir=\"/a\"\nhost=\"h\"\nport=1\nreserve_threads=1\nhost_reserve_threads=3\ndu_root=\"/du\"\nmem_cap=\"1G\"\ndisk_floor=\"20G\"\ndisk_warn=\"60G\"\nvpn_warn_before=\"20m\"\nlink_lost_for=\"6h\"\nssh_alive_interval=5\nssh_alive_count=3\ngpu_idle_after=\"5m\"\ngpu_idle_under_pct=20\nanalytics_history=\"/an\"\nanalytics_history_stale_after=\"2h\"\nproject_roots=[\"/p\"]\nopt_root=\"/o\"\n\
                    win_code=\"/w\"\nclaude_homes=[\"/c\"]\ndesktop_sessions=\"/d\"\nroster=\"/r\"\naway_file=\"/af\"\naway_log=\"/al\"\n\
                    claude_cmd=\"cc\"\nclaude_win_exe=\"e\"\nclaude_win_cwd=\"w\"\nnudge_win_cwd=\"nw\"\nbugs_ledger_cmd=\"b\"\npython_cli=\"p q\"\ntestproof_cmd=\"t {name}\"\nupstream_owner=\"u\"\nqueue_watch_tell=\"qw\"\ngithub_owner=\"go\"\n\
                    upstream_wake_session=\"s\"\nexp_build_file=\"/x\"\nreview_dir=\"/rv\"\ncorrespondence_check_cmd=\"cc\"\nwin_python=\"py\"\nwsl_vhdx=\"/v\"\n\
                    backups_dir=\"/bd\"\nbackups_keep=3\nmachines_file=\"/m.toml\"\n\
                    update_repo=\"o/r\"\nforks=[\"a/b\", \"c/d\"]\nupdate=\"auto\"\nversions_dir=\"/vd\"\n\
                    apps_dir=\"/ad\"\napps_json=\"/aj\"\napp_previews_dir=\"/ap\"\napp_previews_cmd=\"pv\"\ncluster_nodes=[\"n1\"]\ncluster_label=\"L\"\ncoordinator_session=\"C\"\nnever_on=[\"b\"]\ncommand_never=[\"x/\"]\nsealed_rule=\"/sr\"\nvoice_call_url=\"http://v\"\ntap_hold=\"7m\"\nstop_grace=\"5s\"\nbackfill=false\nreserve_from_history=false\n\
                    voice_acts_need_tap=true\nsession_needs_go=true\nsession_auto_per_hour=2\nscratch_roots=[\"/sc\"]\nmem_log_days=7\nmem_log_mb=2\n";
        assert_eq!(KEYS.len(), 69);
        let (set, unset) = (cfg(Some(file), &[HOME]).unwrap(), cfg(None, &[HOME]).unwrap());
        assert_eq!((set.analytics_history, set.analytics_stale_after.0.as_secs()), (AnalyticsFile::Configured("/an".into()), 7200));
        assert_eq!((unset.analytics_history, unset.analytics_stale_after.0.as_secs()), (AnalyticsFile::Default(unset.state_dir.join("analytics/history.jsonl")), 93_600));
        assert!(cfg(Some("analytics_history_stale_after = \"0h\""), &[HOME]).unwrap_err().to_string().contains("analytics_history_stale_after"));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().host_reserve, HostReserve(3));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().du_root, PathBuf::from("/du"));
        assert_eq!((set_days_mb(Some(file)), set_days_mb(None)), ((7, 2), (30, 5)));
        assert_eq!(cfg(None, &[HOME, ("JOB_HOST_RESERVE", "7")]).unwrap().host_reserve, HostReserve(7));
        assert_eq!(cfg(None, &[HOME]).unwrap().du_root, PathBuf::from("/"));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().tap_hold.as_secs(), 420);
        assert_eq!(cfg(None, &[HOME]).unwrap().tap_hold.as_secs(), 600);
        assert!(cfg(Some("tap_hold = \"0m\""), &[HOME]).unwrap_err().to_string().contains("tap_hold"));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().stop_grace.as_secs(), 5);
        assert_eq!(cfg(None, &[HOME]).unwrap().stop_grace.as_secs(), 20);
        assert_eq!(cfg(None, &[HOME, ("JOB_STOP_GRACE", "3s")]).unwrap().stop_grace.as_secs(), 3);
        for bad in ["0s", "26s", "soon"] {
            assert!(cfg(None, &[HOME, ("JOB_STOP_GRACE", bad)]).unwrap_err().to_string().contains("stop_grace"), "{bad}");
        }
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().scratch_roots, vec![PathBuf::from("/sc")]);
        for (k, _, _) in KEYS {
            assert!(file.contains(&format!("\n{k}=")) || file.starts_with(&format!("{k}=")), "the file string lacks the key {k}");
        }
        assert!(!cfg(Some(file), &[HOME]).unwrap().reserve_from_history && cfg(None, &[HOME]).unwrap().reserve_from_history);
        assert!(!cfg(Some(file), &[HOME]).unwrap().backfill);
        assert!(cfg(None, &[HOME]).unwrap().backfill);
        assert!(cfg(None, &[HOME, ("JOB_BACKFILL", "no")]).unwrap_err().to_string().contains("key `backfill`"));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().voice_call_url.as_deref(), Some("http://v"));
        assert_eq!(cfg(Some(file), &[HOME]).unwrap().command_never, ["x/"]);
        let c = cfg(Some(file), &[HOME]).unwrap();
        assert_eq!(c.backups_keep, 3);
        assert_eq!(c.sealed_rule.as_deref(), Some(Path::new("/sr")));
        assert_eq!(c.machines_file, Path::new("/m.toml"));
        assert_eq!((c.apps_dir.as_path(), c.apps_json.as_deref(), c.app_previews_dir.as_path(), c.app_previews_cmd.as_deref()), (Path::new("/ad"), Some(Path::new("/aj")), Path::new("/ap"), Some("pv")));
        let d = cfg(None, &[HOME]).unwrap();
        assert_eq!((c.voice_acts_need_tap, c.session_needs_go, d.voice_acts_need_tap, d.session_needs_go), (true, true, false, false));
        assert_eq!((c.session_auto_per_hour, d.session_auto_per_hour), (2, 4));
        assert!(cfg(None, &[HOME, ("JOB_SESSION_NEEDS_GO", "true")]).unwrap().session_needs_go);
        assert!(cfg(Some("voice_acts_need_tap = \"yes\""), &[HOME]).unwrap_err().to_string().contains("voice_acts_need_tap"));
        assert_eq!((d.apps_dir.as_path(), d.apps_json.as_deref(), d.app_previews_cmd.as_deref()), (Path::new("/h/.local/share/job-rs/apps"), None, None));
        assert_eq!(d.app_previews_dir, d.state_dir.join("app-previews"));
        assert_eq!(cfg(None, &[HOME]).unwrap().machines_file, Path::new("/h/.config/jobs/machines.toml"));
        assert_eq!(c.nudge_win_cwd.as_deref(), Some("nw"));
        assert_eq!(c.python_cli.as_deref(), Some("p q"));
        assert_eq!(c.testproof_cmd.as_deref(), Some("t {name}"));
        assert_eq!(c.github_owner.as_deref(), Some("go"));
        assert_eq!(c.claude_win_cwd.as_deref(), Some("w"));
        assert_eq!(cfg(None, &[HOME, ("JOB_NUDGE_WIN_CWD", "/mnt/c/n")]).unwrap().nudge_win_cwd.as_deref(), Some("/mnt/c/n"));
        assert_eq!(cfg(None, &[HOME]).unwrap().nudge_win_cwd, None);
        assert_eq!(c.wsl_vhdx.as_deref(), Some(Path::new("/v")));
        assert_eq!((c.update_repo.as_str(), c.forks.as_slice(), c.update, c.versions_dir.as_deref()), ("o/r", &["a/b".to_string(), "c/d".to_string()][..], UpdateMode::Auto, Some(Path::new("/vd"))));
    }

    #[test]
    fn the_update_keys_have_defaults_and_refuse_bad_values() {
        let c = cfg(None, &[HOME]).unwrap();
        assert_eq!((c.update_repo.as_str(), c.forks.len(), c.update, c.versions_dir.clone()), (DEFAULT_UPDATE_REPO, 0, UpdateMode::Stay, None));
        let c = cfg(None, &[HOME, ("JOB_FORKS", "a/b, c/d"), ("JOB_UPDATE", "auto")]).unwrap();
        assert_eq!((c.forks, c.update), (vec!["a/b".to_string(), "c/d".to_string()], UpdateMode::Auto));
        for (file, key) in [("update = \"sometimes\"\n", "update"), ("update_repo = \"nope\"\n", "update_repo"), ("forks = [\"a/b\", \"x y/z\"]\n", "forks"), ("forks = \"a/b\"\n", "forks")] {
            let e = cfg(Some(file), &[HOME]).unwrap_err().to_string();
            assert!(e.contains(key), "{file}: {e}");
        }
    }

    #[test]
    fn the_vpn_table_needs_a_way_to_see_it_and_a_readable_limit() {
        let t = "[vpn]\nprocess = \"a\"\nsignin_url = \"http://vpn.example.org\"\n";
        let url = |c: Config| c.vpn.unwrap().signin_url.unwrap().as_str().to_string();
        assert_eq!(url(cfg(Some(t), &[HOME]).unwrap()), "http://vpn.example.org");
        assert_eq!(url(cfg(Some(t), &[HOME, ("JOB_VPN_SIGNIN_URL", "https://vpn.example.org/a")]).unwrap()), "https://vpn.example.org/a");
        for bad in ["vpn.example.org", "javascript:alert(1)", "https://", "https://a b"] {
            assert!(cfg(None, &[HOME, ("JOB_VPN_SIGNIN_URL", bad)]).unwrap_err().to_string().contains("signin_url"), "{bad}");
        }
        assert_eq!(cfg(None, &[HOME]).unwrap().vpn_warn_before.as_secs(), 1800);
        assert_eq!(cfg(None, &[HOME, ("JOB_VPN_WARN_BEFORE", "45m")]).unwrap().vpn_warn_before.as_secs(), 2700);
        assert!(cfg(Some("vpn_warn_before = \"30\""), &[HOME]).unwrap_err().to_string().contains("vpn_warn_before"));
        assert!(cfg(None, &[HOME]).unwrap().vpn.is_none());
        // 11 h 30 min = 41400 s
        let v = cfg(Some("[vpn]\nprocess = \"tunnel\"\nlimit = \"11h30m\"\n"), &[HOME]).unwrap().vpn.unwrap();
        assert_eq!((v.process.as_deref(), v.interface, v.limit_s), (Some("tunnel"), None, Some(41400.0)));
        // a limit without a unit is refused, as `mem_cap`'s bare number is
        for bad in ["[vpn]\nprocess = \"a\"\nlimit = \"10\"", "[vpn]\nprocess = \"a\"\nlimit = 36000", "[vpn]\nlimit = \"1h\"", "[vpn]\nprocess = \"a\"\nlimit = \"soon\"", "[vpn]\nprocess = 3", "[vpn]\nprocess = \"a\"\nhost = \"b\""] {
            assert!(cfg(Some(bad), &[HOME]).unwrap_err().to_string().contains("[vpn]"), "{bad}");
        }
    }

    #[test]
    fn a_gpu_job_counts_as_idle_under_10_pct_for_10_min_unless_set() {
        let rule = |file: Option<&str>| cfg(file, &[HOME]).map(|c| c.gpu_idle);
        let default = rule(None).unwrap();
        assert_eq!((default.after.as_secs(), default.under), (600, Percent(10)));
        let set = rule(Some("gpu_idle_after = \"1h30m\"\ngpu_idle_under_pct = 25")).unwrap();
        assert_eq!((set.after.as_secs(), set.under), (5400, Percent(25)));
        for (file, key) in [("gpu_idle_after = \"soon\"", "gpu_idle_after"), ("gpu_idle_after = \"0m\"", "gpu_idle_after"), ("gpu_idle_under_pct = 0", "gpu_idle_under_pct"), ("gpu_idle_under_pct = 101", "gpu_idle_under_pct")] {
            assert!(rule(Some(file)).unwrap_err().to_string().contains(key), "{file}");
        }
    }

    #[test]
    fn slots_are_tables_with_a_count_and_one_path_per_slot() {
        assert!(cfg(None, &[HOME]).unwrap().slots.is_empty());
        let c = cfg(Some("[slots.build]\ncount = 2\npaths = [\"~/a\", \"/b\"]\n[slots.gpu-2]\ncount = 1\n"), &[HOME]).unwrap();
        let build = &c.slots[&SlotName::parse("build").unwrap()];
        assert_eq!((build.count, build.paths.clone()), (2, vec![PathBuf::from("/h/a"), PathBuf::from("/b")]));
        assert_eq!(SlotName::parse("gpu-2").unwrap().env_var(), "JOB_SLOT_GPU_2");
        for (bad, says) in [
            ("[slots.build]\n", "needs `count`"),
            ("[slots.build]\ncount = 0\n", "1 or more"),
            ("[slots.build]\ncount = 2\npaths = [\"/a\"]\n", "1 folders for count = 2"),
            ("[slots.build]\ncount = 1\nsize = 1\n", "unknown key `size`"),
            ("[slots.Build]\ncount = 1\n", "bad slot name"),
            ("[slots.a-b]\ncount = 1\n[slots.a_b]\ncount = 1\n", "same variable"),
        ] {
            let e = cfg(Some(bad), &[HOME]).unwrap_err().to_string();
            assert!(e.contains(says), "{bad}: {e}");
        }
    }

    #[test]
    fn gpu_auto_start_cpu_memory_limit_is_12g_unless_set() {
        assert_eq!(cfg(None, &[HOME]).unwrap().gpu_auto_cpu_max, CpuMemMax(12 << 30));
        assert_eq!(cfg(Some("[gpu]\nauto_start_max_cpu_mem = \"20G\"\n"), &[HOME]).unwrap().gpu_auto_cpu_max, CpuMemMax(20 << 30));
        for bad in ["[gpu]\nauto_start_max_cpu_mem = 12", "[gpu]\nauto_start_max_cpu_mem = \"12\"", "[gpu]\nmax = \"1G\"", "gpu = 1"] {
            assert!(cfg(Some(bad), &[HOME]).unwrap_err().to_string().contains("[gpu]"), "{bad}");
        }
    }

    #[test]
    fn autoon_reasons_are_on_unless_switched_off() {
        assert!(cfg(None, &[HOME]).unwrap().autoon_reasons);
        assert!(!cfg(Some("[autoon]\nreasons = false\n"), &[HOME]).unwrap().autoon_reasons);
        for bad in ["[autoon]\nreasons = \"no\"", "[autoon]\nmove = true", "autoon = 1"] {
            assert!(cfg(Some(bad), &[HOME]).unwrap_err().to_string().contains("[autoon]"), "{bad}");
        }
    }

    #[test]
    fn project_labels_are_a_table_of_text_and_empty_by_default() {
        assert!(cfg(None, &[HOME]).unwrap().project_labels.is_empty());
        let c = cfg(Some("[project_labels]\n\"opt/jobs\" = \"Workstation\"\nalpha = \"Alpha one\"\n"), &[HOME]).unwrap();
        assert_eq!(c.project_labels, [("opt/jobs".to_string(), "Workstation".to_string()), ("alpha".to_string(), "Alpha one".to_string())], "file order");
        let e = cfg(Some("[project_labels]\nalpha = 3\n"), &[HOME]).unwrap_err().to_string();
        assert!(e.contains("project_labels"), "{e}");
        assert!(cfg(Some("project_labels = \"x\"\n"), &[HOME]).is_err());
    }

    #[test]
    fn cluster_and_alias_keys_default_to_nothing_and_read_from_file_or_environment() {
        let c = cfg(None, &[HOME]).unwrap();
        assert_eq!((c.cluster_nodes.len(), c.cluster_label.as_str(), c.project_aliases.len()), (0, "CLUSTER", 0));
        assert_eq!(c.coordinator_session, "Coordinator");
        let c = cfg(Some("coordinator_session = \"Boss\"\n"), &[HOME]).unwrap();
        assert_eq!(c.coordinator_session, "Boss");
        let c = cfg(Some("cluster_nodes = [\"a\", \"b\"]\ncluster_label = \"LAB\"\n[project_aliases]\nold = \"new\"\n"), &[HOME]).unwrap();
        assert_eq!((c.cluster_nodes, c.cluster_label.as_str(), c.project_aliases), (vec!["a".to_string(), "b".to_string()], "LAB", vec![("old".to_string(), "new".to_string())]));
        let c = cfg(Some("cluster_nodes = [\"a\"]\n"), &[HOME, ("JOB_CLUSTER_NODES", "x, y")]).unwrap();
        assert_eq!(c.cluster_nodes, ["x", "y"], "the environment wins, comma separated");
        assert!(cfg(Some("[project_aliases]\nold = 3\n"), &[HOME]).unwrap_err().to_string().contains("project_aliases"));
        assert!(cfg(Some("cluster_nodes = \"a\"\n"), &[HOME]).is_err());
    }
}
