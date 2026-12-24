//! `job use`, `job update`, `job version`: where the releases come from (GitHub, cached), how a release replaces the installed
//! `job`, and how the services are restarted on it.
//!
//! Flow of a switch: list releases (cache or GitHub) -> pick the release -> download its asset for this machine and its `.sha256`
//! -> compare (a mismatch removes the download and stops: nothing is switched) -> keep it at `<versions>/<owner>/<repo>/<tag>/job`
//! -> run it with `--state-format` and refuse when the state folder is newer than it reads -> remember the binary now in use as
//! `previous` -> point the installed `job` (the path in `install.json`) at it with one atomic rename -> restart the dashboard
//! and the memory guard through the back-end that installed them. Running jobs are separate processes and keep running.

use super::args::Parsed;
use super::ctx::{Ctx, Fail, Res, TEST_ENV};
use super::install::{read_manifest, restart_services};
use crate::core::config::{config_path, real_env, Config, UpdateMode};
use crate::core::state::{self, Mode};
use crate::core::versions::{self as v, Release, Row};
use crate::core::when;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub type R<T> = std::result::Result<T, String>;

/// The address of GitHub's API. A test server (`JOBRS_TEST_UNITS` set) may name its own in `JOB_RELEASES_API`; a real one never does.
const API_ENV: &str = "JOB_RELEASES_API";
const GITHUB_API: &str = "https://api.github.com";
/// A listing is fresh this long; after a failed fetch the next try waits this long.
pub const FRESH_S: f64 = 3600.0;
pub const RETRY_S: f64 = 60.0;
/// The most a download may be.
const DOWNLOAD_MAX: u64 = 400 << 20;

fn api_base() -> String {
    let own = if std::env::var_os(TEST_ENV).is_some() { real_env(API_ENV) } else { None };
    // fallback: no test address means GitHub's API, the only address outside tests
    own.unwrap_or_else(|| GITHUB_API.to_string())
}

pub fn versions_dir(cfg: &Config, home: &Path) -> PathBuf {
    v::versions_dir(cfg.versions_dir.as_deref(), real_env("XDG_DATA_HOME").as_deref(), home)
}

pub fn running(cfg: &Config, home: &Path) -> R<v::Running> {
    v::running(&versions_dir(cfg, home)).map_err(|e| e.to_string())
}

/// The repository whose releases the running binary belongs to (the line in use): its own, else the main one.
pub fn line_in_use(cfg: &Config, run: &v::Running) -> String {
    run.repo.clone().unwrap_or_else(|| cfg.update_repo.clone())  // fallback: a source build has no repository so the main line is the line in use
}

/// Every repository the page lists: the main one, the forks, and the line in use when it is neither.
pub fn repos_of(cfg: &Config, run: &v::Running) -> Vec<String> {
    let mut r = vec![cfg.update_repo.clone()];
    for f in cfg.forks.iter().chain(run.repo.iter()) {
        if !r.contains(f) {
            r.push(f.clone());
        }
    }
    r
}

// ---------------------------------------------------------------------------------------------------- the list

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CacheEntry {
    fetched_at: Option<f64>,
    attempt_at: f64,
    offline_since: Option<f64>,
    error: Option<String>,
    releases: Vec<Release>,
}

/// The releases of one repository as shown: the newest list there is (fresh, or the cached one when GitHub cannot be reached).
#[derive(Debug, Clone)]
pub struct RepoList {
    pub repo: String,
    pub releases: Vec<Release>,
    pub fetched_at: Option<f64>,
    /// Set when the last fetch failed: when the failures began and why. The cached list is shown meanwhile.
    pub offline_since: Option<f64>,
    pub error: Option<String>,
}

static LISTING: Mutex<()> = Mutex::new(());

fn cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("versions_cache.json")
}

fn read_cache(state_dir: &Path) -> R<BTreeMap<String, CacheEntry>> {
    let p = cache_path(state_dir);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is not a release cache: {e}; delete it to start the cache again", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

fn agent(secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(secs)).user_agent("job-versions").build()
}

/// What a failed listing means: `network` (GitHub was not reached), `not_found` (GitHub answered 404: no public releases, or a private
/// repository) or `http` (another status). Read from the message the fetch wrote, so an older cache file classifies the same way.
pub fn error_kind(msg: &str) -> &'static str {
    if msg.ends_with(": HTTP 404") {
        "not_found"
    } else if msg.contains(": HTTP ") {
        "http"
    } else {
        "network"
    }
}

fn http_error(url: &str, e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("GET {url}: HTTP {code}"),
        ureq::Error::Transport(t) => format!("GET {url}: {t}"),
    }
}

fn fetch_releases(repo: &str) -> R<Vec<Release>> {
    let url = format!("{}/repos/{repo}/releases?per_page=100", api_base());
    let body = agent(10).get(&url).set("Accept", "application/vnd.github+json").call().map_err(|e| http_error(&url, e))?.into_string().map_err(|e| format!("GET {url}: {e}"))?;
    v::parse_releases(repo, &body).map_err(|e| e.to_string())
}

fn download(url: &str) -> R<Vec<u8>> {
    let r = agent(300).get(url).call().map_err(|e| http_error(url, e))?;
    let mut out = vec![];
    r.into_reader().take(DOWNLOAD_MAX + 1).read_to_end(&mut out).map_err(|e| format!("GET {url}: {e}"))?;
    if out.len() as u64 > DOWNLOAD_MAX {
        return Err(format!("GET {url}: more than {} MB", DOWNLOAD_MAX >> 20));
    }
    Ok(out)
}

/// The releases of each repository. A listing fetched less than an hour ago is reused (`force` fetches anyway); a failed fetch
/// returns the cached list with the reason and the time the failures began (no list at all when nothing was ever fetched).
pub fn list_repos(state_dir: &Path, repos: &[String], now: f64, force: bool) -> R<Vec<RepoList>> {
    let _one_at_a_time = LISTING.lock().expect("listing lock");
    let mut cache = read_cache(state_dir)?;
    let mut changed = false;
    let mut out = vec![];
    for repo in repos {
        let e = cache.entry(repo.clone()).or_default();
        let wait = if e.error.is_some() { RETRY_S } else { FRESH_S };
        if force || e.fetched_at.is_none() && e.error.is_none() || now - e.attempt_at >= wait {
            e.attempt_at = now;
            match fetch_releases(repo) {
                Ok(r) => *e = CacheEntry { fetched_at: Some(now), attempt_at: now, offline_since: None, error: None, releases: r },
                Err(msg) => {
                    e.offline_since.get_or_insert(now);
                    e.error = Some(msg);
                }
            }
            changed = true;
        }
        out.push(RepoList { repo: repo.clone(), releases: e.releases.clone(), fetched_at: e.fetched_at, offline_since: e.offline_since, error: e.error.clone() });
    }
    if changed && !state::is_shadow() {
        state::create_dir_all(state_dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string(&cache).expect("a cache serialises");
        state::write_atomic(&cache_path(state_dir), text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// The main release list and the fork releases of `lists` (the first is the main repository), as rows.
pub fn rows_of(main_repo: &str, lists: &[RepoList]) -> Vec<Row> {
    let main: Vec<Release> = lists.iter().filter(|l| l.repo == main_repo).flat_map(|l| l.releases.clone()).collect();
    let forks: Vec<Release> = lists.iter().filter(|l| l.repo != main_repo).flat_map(|l| l.releases.clone()).collect();
    v::lineage(&main, &forks)
}

// ---------------------------------------------------------------------------------------------------- the switch

/// What a switch did.
#[derive(Debug, Clone, PartialEq)]
pub struct Switched {
    pub repo: Option<String>,
    /// The tag now in use, or the commit of a source build (going back to one).
    pub label: String,
    /// False: that binary was already the one in use.
    pub changed: bool,
    pub bin: PathBuf,
}

fn io(what: &str, p: &Path, e: std::io::Error) -> String {
    format!("cannot {what} {}: {e}", p.display())
}

fn previous_path(vd: &Path) -> PathBuf {
    vd.join("previous.json")
}

/// The binary `job use previous` returns to, if one was kept.
pub fn previous(vd: &Path) -> R<Option<PathBuf>> {
    let p = previous_path(vd);
    match std::fs::read_to_string(&p) {
        Ok(t) => {
            let j: Value = serde_json::from_str(&t).map_err(|e| format!("{} is not JSON: {e}", p.display()))?;
            Ok(Some(PathBuf::from(j["path"].as_str().ok_or_else(|| format!("{} has no \"path\"", p.display()))?)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io("read", &p, e)),
    }
}

/// The version a kept binary is (its place says).
pub fn label_of(vd: &Path, bin: &Path) -> (Option<String>, String) {
    let r = v::identify(bin, vd, (None, None), None);
    (r.repo, r.tag.or(r.commit).unwrap_or_else(|| bin.display().to_string()))  // fallback: a binary kept outside the versions folder is labelled by its path
}

/// Run `bin args`, again for a moment while the file is "busy": a thread of this process that forks holds the write handle of a
/// file just written until it execs.
fn run_bin(bin: &Path, args: &[&str]) -> R<crate::run::proc::Out> {
    let mut tries = 0;
    loop {
        match crate::run::proc::run(std::process::Command::new(bin).args(args), Some(Duration::from_secs(15))) {
            Err(e) if e.to_string().contains("Text file busy") && tries < 50 => {  // fallback: a binary busy for a moment is tried again up to fifty times, then refused below
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("{} does not run: {e}", bin.display())),
            Ok(o) => return Ok(o),
        }
    }
}

/// The highest state format `bin` reads. The binary must first run: `--version` must exit 0, else it is refused (a switch never
/// leaves the install on a binary that does not start). A release made before the number existed then does not know
/// `--state-format`; it reads format 1, and that is said (a counted fallback).
fn format_of(bin: &Path) -> R<u32> {
    let ver = run_bin(bin, &["--version"])?;
    if !ver.succeeded() {
        return Err(format!("{} does not start: --version exited with {}: {}. Nothing was switched", bin.display(), ver.code.map_or("a signal".into(), |c| c.to_string()), ver.stderr.trim().lines().next().unwrap_or("no message")));  // fallback: an exit with no message shows that phrase in the reason
    }
    let o = run_bin(bin, &["--state-format"])?;
    if !o.succeeded() {
        crate::core::fallback::used("state format", format!("{} --state-format exited with {}: {}", bin.display(), o.code.map_or("a signal".into(), |c| c.to_string()), o.stderr.trim().lines().next().unwrap_or("no message")), "format 1 (a release without the number predates it)");  // fallback: an exit with no message shows that phrase in the reason
        return Ok(1);
    }
    o.stdout.trim().parse().map_err(|_| format!("{} --state-format printed {:?}, not a number", bin.display(), o.stdout.trim()))
}

/// Write `bytes` as an executable at `dest`: to a temporary file beside it, then one rename, so `dest` is never half written. The
/// temporary file is removed when the write fails.
fn write_exec(dest: &Path, write: impl FnOnce(&Path) -> std::io::Result<()>) -> R<()> {
    use std::os::unix::fs::PermissionsExt;
    let part = dest.with_file_name(format!(".job.part.{}", std::process::id()));
    let r = write(&part).and_then(|_| std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))).and_then(|_| std::fs::rename(&part, dest));
    if let Err(e) = r {
        let _ = std::fs::remove_file(&part); // fallback: the half-written temporary file may already be gone
        return Err(io("write", dest, e));
    }
    Ok(())
}

/// Leftover temporary files of a killed run in `dir`.
fn clean_parts(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {  // fallback: a folder that cannot be listed has no leftovers to clean
        for e in rd.flatten() {  // fallback: a leftover that cannot be listed is not cleaned
            if e.file_name().to_string_lossy().starts_with(".job.part.") {
                let _ = std::fs::remove_file(e.path()); // fallback: a leftover that is already gone needs no cleaning
            }
        }
    }
}

/// Download, check and keep the binary of `rel` for this machine; the path of the kept file. A checksum that differs leaves nothing
/// kept and nothing switched.
pub fn fetch_release(cfg: &Config, home: &Path, rel: &Release) -> R<PathBuf> {
    let name = v::this_asset().map_err(|e| e.to_string())?;
    let asset = rel.asset(&name).ok_or_else(|| format!("{} {} has no build for this machine ({name}); its assets: {}", rel.repo, rel.tag, rel.assets.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")))?;
    let sum = rel.asset(&format!("{name}.sha256")).ok_or_else(|| format!("{} {} has no {name}.sha256, so the download cannot be checked", rel.repo, rel.tag))?;
    let want = v::checksum_in(&String::from_utf8_lossy(&download(&sum.url)?)).map_err(|e| format!("{} of {}: {e}", sum.name, rel.tag))?;
    let dir = versions_dir(cfg, home).join(&rel.repo).join(&rel.tag);
    let bin = dir.join("job");
    clean_parts(&dir);
    if bin.is_file() && v::sha256_hex(&std::fs::read(&bin).map_err(|e| io("read", &bin, e))?) == want {
        return Ok(bin);
    }
    let bytes = download(&asset.url)?;
    let got = v::sha256_hex(&bytes);
    if got != want {
        return Err(format!("the checksum of {name} of {} does not match {name}.sha256 (got {got}, want {want}); nothing was switched", rel.tag));
    }
    state::create_dir_all(&dir).map_err(|e| e.to_string())?;
    write_exec(&bin, |p| std::fs::write(p, &bytes))?;
    Ok(bin)
}

/// The install path (`exe` of `install.json`) and what is there now.
fn installed_path() -> R<PathBuf> {
    read_manifest().map(|m| m.exe).map_err(|f| super::ctx::describe(&f))
}

// ---------------------------------------------------------------------------------------------------- the lock and the pending switch

/// One switch at a time (the command line, the dashboard and the automatic update): an exclusive lock on `<versions>/.switch.lock`
/// held from the download to the end of the check after the restart.
/// Waits at most `wait_s` seconds; then it is an error naming the cause (a request never waits forever behind another switch).
pub fn lock_switch(vd: &Path, wait_s: u64) -> R<state::FileLock> {
    state::create_dir_all(vd).map_err(|e| e.to_string())?;
    let t0 = std::time::Instant::now();
    loop {
        if let Some(l) = state::FileLock::try_acquire(&vd.join(".switch.lock")).map_err(|e| e.to_string())? {
            return Ok(l);
        }
        if t0.elapsed() >= Duration::from_secs(wait_s) {
            return Err(format!("another switch is running (it holds {}); try again when it has finished", vd.join(".switch.lock").display()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// How long a request (the page, the automatic update) waits for another switch.
const API_LOCK_WAIT_S: u64 = 10;
/// How long a command waits for another switch.
const CLI_LOCK_WAIT_S: u64 = 180;

fn pending_path(vd: &Path) -> PathBuf {
    vd.join("pending.json")
}

/// A helper has this long to take the lock after the switch was written; a pending record older than that with the lock free was left
/// by a process that died.
const START_GRACE_S: f64 = 20.0;

/// A switch is written here when the link moves and removed when the services answer on the new binary.
fn read_pending(vd: &Path) -> R<Option<Value>> {
    let p = pending_path(vd);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t).map(Some).map_err(|e| format!("{} is not JSON: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io("read", &p, e)),
    }
}

fn clear_pending(vd: &Path) -> R<()> {
    let p = pending_path(vd);
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()), // fallback: no pending record is the state wanted
        Err(e) => Err(io("remove", &p, e)),
    }
}

/// Point `install` at `bin` with one atomic rename of a new link over it (an absolute link target).
fn link_to(install: &Path, bin: &Path) -> R<()> {
    let tmp = install.with_file_name(format!(".job-link.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp); // fallback: a leftover of an earlier run may or may not exist
    std::os::unix::fs::symlink(bin, &tmp).map_err(|e| io("link", &tmp, e))?;
    std::fs::rename(&tmp, install).map_err(|e| {
        let _ = std::fs::remove_file(&tmp); // fallback: the new link is useless once the rename failed
        io("replace", install, e)
    })
}

/// What the install path points at now, absolute (a relative link is read from its own folder).
fn link_target(install: &Path) -> R<PathBuf> {
    let t = std::fs::read_link(install).map_err(|e| io("read the link", install, e))?;
    let abs = if t.is_absolute() { t } else { install.parent().unwrap_or(Path::new("/")).join(t) };  // fallback: an install path with no folder is relative to the root
    // `..` and links inside the target are resolved, so the stored path is the file itself
    std::fs::canonicalize(&abs).map_err(|e| io("resolve", &abs, e))
}

/// Point the installed `job` at `bin`: refuse a binary that does not start and a state folder newer than `bin` reads, keep what
/// was in use as `previous`, record the switch as pending (the check after the restart rolls it back when the dashboard does not
/// answer), then one atomic rename of a new link over the installed path. The caller holds the switch lock.
pub fn activate(cfg: &Config, home: &Path, bin: &Path) -> R<Switched> {
    let vd = versions_dir(cfg, home);
    let install = installed_path()?;
    if let Some(p) = read_pending(&vd)? {
        if when::now() - p["at"].as_f64().unwrap_or(0.0) < START_GRACE_S {  // fallback: a record with no time counts as old
            return Err("the last switch is still being started; try again in a minute".into());
        }
        // the lock is ours, so no helper holds it: the process that switched died before it checked the restart
        let msg = rollback(cfg, home, &p, "the switch was never checked (its process ended)")?;
        eprintln!("job: {msg}");
    }
    let reads = format_of(bin)?;
    let have = v::state_format(&cfg.state_dir).map_err(|e| e.to_string())?;
    let (repo, label) = label_of(&vd, bin);
    if have > reads {
        let by = v::read_format(&cfg.state_dir).map_err(|e| e.to_string())?.map(|(_, b)| b).unwrap_or_default(); // fallback: only a format above 1 has a file, so a writer is named whenever this fires
        return Err(format!("the state folder is format {have} (written by {by}); {label} reads formats up to {reads}, so switching would damage it. Use {by} or newer. Nothing was switched"));
    }
    let canon = |p: &Path| std::fs::canonicalize(p).map_err(|e| io("resolve", p, e));
    let meta = std::fs::symlink_metadata(&install).map_err(|e| io("read", &install, e))?;
    let current = if meta.file_type().is_symlink() { link_target(&install)? } else { keep_installed(cfg, home, &install)? };
    if canon(&current)? == canon(bin)? {
        return Ok(Switched { repo, label, changed: false, bin: bin.to_path_buf() });
    }
    let previous_before = std::fs::read_to_string(previous_path(&vd)).ok(); // fallback: no previous.json yet means nothing to restore on a rollback
    let pending = json!({"from": current.display().to_string(), "to": bin.display().to_string(), "previous_before": previous_before, "at": when::now()});
    state::write_atomic(&pending_path(&vd), pending.to_string().as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    if let Err(e) = link_to(&install, bin) {
        clear_pending(&vd)?;
        return Err(e);
    }
    // previous.json names the old binary only once the link has moved
    let text = json!({"path": current.display().to_string(), "kept_at": when::now()}).to_string();
    state::write_atomic(&previous_path(&vd), text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    Ok(Switched { repo, label, changed: true, bin: bin.to_path_buf() })
}

/// A regular file at the install path (a build from source, or the file install.sh put there) is kept in the versions folder before
/// the link replaces it, so `job use previous` can come back. A release binary goes where its release would be kept, a source
/// build under `_local/source/<commit>-<checksum prefix>` (so a rebuild of the same commit is a new copy). The copy is made beside
/// its place and renamed into it, and a copy already there counts only when its checksum is the file's. The path of the kept copy.
fn keep_installed(cfg: &Config, home: &Path, install: &Path) -> R<PathBuf> {
    let vd = versions_dir(cfg, home);
    let bytes = std::fs::read(install).map_err(|e| io("read", install, e))?;
    let sum = v::sha256_hex(&bytes);
    let own = std::fs::canonicalize(install).ok() == std::env::current_exe().ok().and_then(|e| std::fs::canonicalize(e).ok());  // fallback: a path that cannot be resolved is not the running binary
    let run = if own { running(cfg, home)? } else { v::Running { repo: None, tag: None, commit: None } };
    let dir = match (&run.repo, &run.tag) {
        (Some(r), Some(t)) => vd.join(r).join(t),
        _ => vd.join(v::LOCAL_OWNER).join("source").join(format!("{}-{}", run.commit.clone().unwrap_or_else(|| "nocommit".into()), &sum[..8])),  // fallback: a source build with no commit is named by its checksum alone
    };
    let dest = dir.join("job");
    state::create_dir_all(&dir).map_err(|e| e.to_string())?;
    clean_parts(&dir);
    let same = std::fs::read(&dest).is_ok_and(|b| v::sha256_hex(&b) == sum);  // fallback: a copy that cannot be read is not the file
    if !same {
        write_exec(&dest, |p| std::fs::write(p, &bytes))?;
    }
    Ok(dest)
}

/// Switch to a release (the switch lock is taken for the download and the link; the caller restarts).
pub fn switch_release(cfg: &Config, home: &Path, rel: &Release) -> R<Switched> {
    let _lock = lock_switch(&versions_dir(cfg, home), API_LOCK_WAIT_S)?;
    switch_release_locked(cfg, home, rel)
}

fn switch_release_locked(cfg: &Config, home: &Path, rel: &Release) -> R<Switched> {
    let bin = fetch_release(cfg, home, rel)?;
    activate(cfg, home, &bin)
}

pub fn switch_previous(cfg: &Config, home: &Path) -> R<Switched> {
    let _lock = lock_switch(&versions_dir(cfg, home), API_LOCK_WAIT_S)?;
    switch_previous_locked(cfg, home)
}

fn switch_previous_locked(cfg: &Config, home: &Path) -> R<Switched> {
    let vd = versions_dir(cfg, home);
    let bin = previous(&vd)?.ok_or_else(|| "there is no previous version kept yet".to_string())?;
    if !bin.is_file() {
        return Err(format!("the previous version {} is gone", bin.display()));
    }
    activate(cfg, home, &bin)
}

// ---------------------------------------------------------------------------------------------------- restart and check

/// How long the dashboard has to answer after a restart.
fn verify_secs() -> u64 {
    let own = if std::env::var_os(TEST_ENV).is_some() { real_env("JOB_VERIFY_S").and_then(|s| s.parse().ok()) } else { None };  // fallback: no test value means the real wait of a minute and a half
    own.unwrap_or(90)  // fallback: no test value means the real wait of a minute and a half
}

/// Whether `bin` has the Versions page (it knows `job use`): a release older than that has no `/api/versions` to ask.
fn has_versions_page(bin: &Path) -> bool {
    run_bin(bin, &["use", "--help"]).is_ok_and(|o| o.succeeded() && o.stdout.starts_with("usage: job use"))  // fallback: a binary that does not run `use --help` has no Versions page to ask
}

/// Whether the dashboard of `cfg` answers `/` and `/api/status` and, when the new version has the Versions page (`has_page`), says
/// it runs `expect` (a tag or a commit). The error says which step failed.
fn answers_as(cfg: &Config, expect: &str, has_page: bool) -> R<()> {
    let host = if cfg.host == "0.0.0.0" || cfg.host.is_empty() { "127.0.0.1" } else { cfg.host.as_str() };
    let base = format!("http://{host}:{}", cfg.port);
    let a = agent(5);
    for path in ["/", "/api/status"] {
        a.get(&format!("{base}{path}")).call().map_err(|e| format!("GET {path}: {e}"))?;
    }
    if !has_page {
        return Ok(());
    }
    let r = a.get(&format!("{base}/api/versions")).call().map_err(|e| format!("GET /api/versions: {e}"))?;
    let j: Value = serde_json::from_str(&r.into_string().map_err(|e| format!("GET /api/versions: {e}"))?).map_err(|e| format!("GET /api/versions: not JSON: {e}"))?;
    if j["current"]["tag"] == json!(expect) || j["current"]["commit"] == json!(expect) {
        Ok(())
    } else {
        Err(format!("the dashboard runs {} not {expect}", j["current"]))
    }
}

/// Restart the services and wait for the dashboard to answer as the pending switch's new version. When it does not, put the old
/// link back (and the old `previous`), restart again and return an error saying so. The caller holds the switch lock. Without a
/// pending switch it only restarts.
pub fn restart_and_check(cfg: &Config, home: &Path) -> R<()> {
    let vd = versions_dir(cfg, home);
    let m = read_manifest().map_err(|f| super::ctx::describe(&f))?;
    let Some(p) = read_pending(&vd)? else {
        return restart_services(&m, &cfg.state_dir, false).map_err(|f| super::ctx::describe(&f));
    };
    let to = PathBuf::from(p["to"].as_str().ok_or("pending.json has no \"to\"")?);
    let expect = label_of(&vd, &to).1;
    // a binary kept outside the versions folder (a link the user made) has no version name to compare: only that the dashboard answers counts
    let has_page = to.starts_with(&vd) && has_versions_page(&to);
    let started = restart_services(&m, &cfg.state_dir, false).map_err(|f| super::ctx::describe(&f));
    let outcome = started.and_then(|_| {
        let t0 = std::time::Instant::now();
        let mut last = String::from("no answer yet");
        while t0.elapsed() < Duration::from_secs(verify_secs()) {
            match answers_as(cfg, &expect, has_page).and_then(|_| super::install::services_up(&m).map_err(|f| super::ctx::describe(&f))) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Err(format!("the dashboard did not answer as {expect} within {} s (last check: {last})", verify_secs()))
    });
    match outcome {
        Ok(()) => clear_pending(&vd),
        Err(why) => {
            note_failed_update(&cfg.state_dir, &expect, &why);
            Err(rollback(cfg, home, &p, &why)?)
        }
    }
}

/// Put the old version back after a switch that failed or was never checked: the old link, the old `previous`, no pending record,
/// the services restarted on it (a start that failed is killed whatever it became). The message says what happened.
fn rollback(cfg: &Config, home: &Path, p: &Value, why: &str) -> R<String> {
    let vd = versions_dir(cfg, home);
    let m = read_manifest().map_err(|f| super::ctx::describe(&f))?;
    let from = PathBuf::from(p["from"].as_str().ok_or("pending.json has no \"from\"")?);
    link_to(&m.exe, &from).map_err(|e| format!("{why}; and the old version could not be put back: {e}"))?;
    match p["previous_before"].as_str() {
        Some(t) => state::write_atomic(&previous_path(&vd), t.as_bytes(), Mode::Default).map_err(|e| e.to_string())?,
        None => {
            let _ = std::fs::remove_file(previous_path(&vd)); // fallback: there was no previous before this switch, so none is left
        }
    }
    clear_pending(&vd)?;
    let back = restart_services(&m, &cfg.state_dir, true).map_err(|f| super::ctx::describe(&f));
    Ok(format!("{why}; rolled back to {}{}", label_of(&vd, &from).1, back.err().map(|e| format!(" (restarting it failed too: {e})")).unwrap_or_default()))  // fallback: a restart that worked adds nothing to the message
}

/// Remember that the automatic update must not try `tag` again: the page shows it and the next check skips it.
fn note_failed_update(state_dir: &Path, tag: &str, why: &str) {
    let p = state_dir.join("versions_auto.json");
    let mut v: Value = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));  // fallback: no readable record starts a new one
    v["failed"] = json!({"tag": tag, "why": why, "at": when::now()});
    if let Err(e) = state::write_atomic(&p, v.to_string().as_bytes(), Mode::Default) {
        eprintln!("job: cannot record the failed update in {}: {e}", p.display());
    }
}

/// At the start of `job serve`: a pending switch whose process died (no helper holds the lock, and the record is old) is settled. When
/// this very binary is the new version, it started, so the record is cleared; otherwise the switch is rolled back.
pub fn settle_dead_pending(cfg: &Config, home: &Path) -> R<Option<String>> {
    let vd = versions_dir(cfg, home);
    // a fresh home has no versions folder yet
    state::create_dir_all(&vd).map_err(|e| e.to_string())?;
    let Some(_lock) = state::FileLock::try_acquire(&vd.join(".switch.lock")).map_err(|e| e.to_string())? else { return Ok(None) };
    let Some(p) = read_pending(&vd)? else { return Ok(None) };
    if when::now() - p["at"].as_f64().unwrap_or(0.0) < START_GRACE_S {  // fallback: a record with no time counts as old
        return Ok(None);
    }
    let me = std::env::current_exe().and_then(std::fs::canonicalize).map_err(|e| format!("cannot find the running binary: {e}"))?;
    if p["to"].as_str().and_then(|t| std::fs::canonicalize(t).ok()) == Some(me) {  // fallback: a target that cannot be resolved is not this binary
        clear_pending(&vd)?;
        return Ok(Some("a switch to this version was never checked; this version started, so it stands".into()));
    }
    rollback(cfg, home, &p, "a switch was never checked (its process ended)").map(Some)
}

/// Start `<the binary in use before the switch> _restart --verify` on its own, a second from now, so the answer to the page that asked leaves first. The
/// process restarts the services (the dashboard that asked among them) and checks them. Under systemd it runs as a transient unit, so
/// stopping the dashboard's unit does not stop it.
pub fn restart_later(cfg: &Config, home: &Path) -> R<()> {
    use std::os::unix::process::CommandExt;
    let m = read_manifest().map_err(|f| super::ctx::describe(&f))?;
    // the helper is the binary that was in use before the switch (the new one may be the very thing that fails to start)
    let vd = versions_dir(cfg, home);
    let helper = PathBuf::from(read_pending(&vd)?.and_then(|p| p["from"].as_str().map(String::from)).ok_or("there is no pending switch to restart for")?);
    std::thread::Builder::new()
        .name("restart".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            let r = if m.kind == super::install::Kind::Systemd {
                let unit = format!("{}-switch-{}", m.units.first().map(|u| u.trim_end_matches(".service")).unwrap_or("jobs"), std::process::id());  // fallback: a manifest with no unit names uses a generic transient unit name
                let mut c = crate::core::userbus::command("systemd-run");
                c.args(["--user", "--collect", "--quiet", "--wait", &format!("--unit={unit}")]);
                for (k, val) in std::env::vars().filter(|(k, _)| k.starts_with("JOB_") || k.starts_with("JOBS_") || k.starts_with("JOBRS_") || matches!(k.as_str(), "PATH" | "HOME" | "TZ" | "XDG_CONFIG_HOME" | "XDG_STATE_HOME" | "XDG_DATA_HOME")) {
                    c.arg(format!("--setenv={k}={val}"));
                }
                c.arg(&helper).args(["_restart", "--verify"]).stdin(std::process::Stdio::null()).status().and_then(|st| if st.success() { Ok(()) } else { Err(std::io::Error::other(format!("the helper unit {unit} ended with {st}"))) })
            } else {
                std::process::Command::new(&helper).args(["_restart", "--verify"]).stdin(std::process::Stdio::null()).process_group(0).spawn().and_then(|mut c| c.wait()).and_then(|st| if st.success() { Ok(()) } else { Err(std::io::Error::other(format!("the helper ended with {st}"))) })
            };
            if let Err(e) = r {
                eprintln!("job serve: the restart of the services did not finish well: {e}");
            }
        })
        .map_err(|e| format!("cannot start a thread: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------- config edits

/// Set `key = value` (a TOML value) in the config file: the line of the key is replaced, else a line is added. A key whose value
/// does not sit on one line is refused. The new text must still be a valid config.
pub fn set_config(key: &str, value: &str) -> R<()> {
    let path = config_path(&real_env).map_err(|e| e.to_string())?;
    let old = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), // fallback: no file yet: this makes it
        Err(e) => return Err(io("read", &path, e)),
    };
    let line = format!("{key} = {value}");
    let mut done = false;
    let mut lines: Vec<String> = vec![];
    for l in old.lines() {
        let is_key = l.trim_start().strip_prefix(key).is_some_and(|r| r.trim_start().starts_with('='));
        if is_key {
            if l.trim_end().ends_with('[') || (l.contains('[') && !l.contains(']')) {
                return Err(format!("{} holds `{key}` over several lines; put it on one line first", path.display()));
            }
            lines.push(line.clone());
            done = true;
        } else {
            lines.push(l.to_string());
        }
    }
    if !done {
        lines.push(line);
    }
    let text = lines.join("\n") + "\n";
    Config::parse(Some(&text), &path.display().to_string(), &real_env).map_err(|e| format!("the new config would not be valid: {e}"))?;
    if let Some(dir) = path.parent() {
        state::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    state::write_atomic(&path, text.as_bytes(), Mode::Default).map_err(|e| e.to_string())
}

/// The environment variable that would override a key set in the file, when it is set.
pub fn env_override(var: &str) -> R<()> {
    match real_env(var).filter(|x| !x.is_empty()) {
        Some(_) => Err(format!("the environment variable {var} is set and wins over the config file; unset it first")),
        None => Ok(()),
    }
}

pub fn set_mode(mode: UpdateMode) -> R<()> {
    env_override("JOB_UPDATE")?;
    set_config("update", &format!("\"{}\"", mode.word()))
}

/// Add or remove a fork in the config; the list as it is afterwards.
pub fn edit_forks(repo: &str, add: bool) -> R<Vec<String>> {
    if !v::valid_repo(repo) {
        return Err(format!("{repo:?} is not a GitHub name like OWNER/REPO"));
    }
    env_override("JOB_FORKS")?;
    let cfg = Config::load().map_err(|e| e.to_string())?;
    let mut forks = cfg.forks.clone();
    if add {
        if repo == cfg.update_repo {
            return Err(format!("{repo} is the main line, not a fork"));
        }
        if forks.iter().any(|f| f == repo) {
            return Err(format!("{repo} is already added"));
        }
        forks.push(repo.to_string());
    } else {
        if !forks.iter().any(|f| f == repo) {
            return Err(format!("{repo} is not among the forks ({})", if forks.is_empty() { "none added".to_string() } else { forks.join(", ") }));
        }
        forks.retain(|f| f != repo);
    }
    let value = toml::Value::Array(forks.iter().map(|f| toml::Value::String(f.clone())).collect()).to_string();
    set_config("forks", &value)?;
    Ok(forks)
}

// ---------------------------------------------------------------------------------------------------- commands

fn fail(m: String) -> Fail {
    Fail::Msg(format!("job: {m}"))
}

fn now() -> f64 {
    when::now()
}

/// `HH:MM` local time.
pub fn hm(t: f64) -> String {
    when::format_in(t, &when::local_zone(), "%H:%M").unwrap_or_else(|e| format!("({e})")) // fallback: a time that cannot be formatted shows the reason in its place
}

/// The release a `job use` argument names on `repo`.
pub fn pick<'a>(lists: &'a [RepoList], repo: &str, tag: &str) -> R<&'a Release> {
    let l = lists.iter().find(|l| l.repo == repo).ok_or_else(|| format!("{repo} is not a listed repository"))?;
    if let Some(e) = &l.error {
        if l.releases.is_empty() {
            return Err(format!("cannot list the releases of {repo}: {e}"));
        }
    }
    let asset = v::this_asset().map_err(|e| e.to_string())?;
    let rel = if tag == "latest" { v::newest(&l.releases, &asset) } else { l.releases.iter().find(|r| r.tag == tag) };
    rel.ok_or_else(|| format!("{repo} has no release {}{}", if tag == "latest" { "to take (none that is not a pre-release and has a build for this machine)".to_string() } else { tag.to_string() }, if l.releases.is_empty() { String::new() } else { format!("; it has {}", l.releases.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>().join(", ")) }))
}

fn report(s: &Switched, restart: bool) {
    if !s.changed {
        println!("job: already using {}", s.label);
        return;
    }
    println!("job: now using {}{}", s.label, s.repo.as_ref().map(|r| format!(" ({r})")).unwrap_or_default());  // fallback: a binary with no repository shows no repository name
    println!("job: `job use previous` goes back");
    if restart {
        println!("job: the dashboard and the memory guard restart on it; running jobs are separate processes and keep running");
    } else {
        println!("job: restart the dashboard and the memory guard to run it (`job _restart`); running jobs keep running");
    }
}

/// In auto mode a move to an older version would be undone by the next update: it switches the mode to stay. The message says so.
pub fn stay_when_older(cfg: &Config, run: &v::Running, target_tag: &str, target_repo: Option<&str>) -> R<Option<String>> {
    let older = match (run.tag.as_deref().and_then(v::Semver::parse), v::Semver::parse(target_tag)) {
        (Some(cur), Some(t)) => t < cur && target_repo.is_none_or(|r| Some(r) == run.repo.as_deref() || run.repo.is_none()),
        _ => false,
    };
    if cfg.update != UpdateMode::Auto || !older {
        return Ok(None);
    }
    set_mode(UpdateMode::Stay)?;
    Ok(Some(format!("{target_tag} is older than the version you used, so the update mode is now \"stay on this one\" (otherwise the next update would undo this)")))
}

fn do_use(ctx: &Ctx, tag: &str, fork: Option<&str>, restart: bool) -> R<i32> {
    let cfg = &ctx.cfg;
    let vd = versions_dir(cfg, &ctx.home);
    let _lock = lock_switch(&vd, CLI_LOCK_WAIT_S)?;
    let run = running(cfg, &ctx.home)?;
    let (s, note) = if tag == "previous" {
        if fork.is_some() {
            return Err("`previous` takes no --fork".into());
        }
        let prev = previous(&vd)?.map(|p| label_of(&vd, &p).1);
        let s = switch_previous_locked(cfg, &ctx.home)?;
        let note = match prev { Some(l) if s.changed => stay_when_older(cfg, &run, &l, None)?, _ => None };  // fallback: no previous version means there is nothing to compare for the older rule
        (s, note)
    } else {
        let repo = match fork {
            Some(f) if v::valid_repo(f) => f.to_string(),
            Some(f) => return Err(format!("--fork {f:?} is not a GitHub name like OWNER/REPO")),
            None => line_in_use(cfg, &run),
        };
        let mut repos = repos_of(cfg, &run);
        if !repos.contains(&repo) {
            repos.push(repo.clone());
        }
        let lists = list_repos(&cfg.state_dir, &repos, now(), true)?;
        let rel = pick(&lists, &repo, tag)?;
        if run.repo.as_deref() == Some(repo.as_str()) && run.tag.as_deref() == Some(rel.tag.as_str()) {
            println!("job: already using {}", rel.tag);
            return Ok(0);
        }
        let s = switch_release_locked(cfg, &ctx.home, rel)?;
        let note = if s.changed { stay_when_older(cfg, &run, &rel.tag, Some(&repo))? } else { None };
        (s, note)
    };
    if s.changed && !restart {
        clear_pending(&vd)?; // nothing restarts, so nothing is checked
    }
    if s.changed && restart {
        // the old line is not printed as "goes back" until the new version has answered
        restart_and_check(cfg, &ctx.home)?;
    }
    report(&s, restart && s.changed);
    if let Some(n) = note {
        println!("job: {n}");
    }
    Ok(0)
}

pub fn cmd_use(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    do_use(ctx, p.id(), p.val("fork"), !p.flag("no_restart")).map_err(fail)
}

pub fn cmd_update(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    do_use(ctx, "latest", None, !p.flag("no_restart")).map_err(fail)
}

/// `job _restart [--verify]`: restart the services on the installed binary. With `--verify` (what the dashboard starts after a switch
/// it was asked for) it holds the switch lock, waits for the dashboard to answer as the new version and rolls the switch back if not.
pub fn cmd_restart(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    if p.flag("verify") {
        let _lock = lock_switch(&versions_dir(&ctx.cfg, &ctx.home), CLI_LOCK_WAIT_S).map_err(fail)?;
        return match restart_and_check(&ctx.cfg, &ctx.home) {
            Ok(()) => Ok(0),
            Err(e) => {
                eprintln!("job: switch failed: {e}");
                Err(Fail::Code(1))
            }
        };
    }
    restart_services(&read_manifest()?, &ctx.cfg.state_dir, false)?;
    Ok(0)
}

pub fn cmd_version(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let words: Vec<&str> = p.pos.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["list"] => list_cmd(ctx).map_err(fail),
        ["fork", "add", repo] => edit_forks(repo, true).map(|f| println!("job: forks: {}", f.join(", "))).map(|_| 0).map_err(fail),
        ["fork", "rm", repo] => edit_forks(repo, false).map(|f| println!("job: forks: {}", if f.is_empty() { "none".into() } else { f.join(", ") })).map(|_| 0).map_err(fail),
        _ => Err(Fail::Msg(format!("job version: expected nothing, `list`, `fork add OWNER/REPO` or `fork rm OWNER/REPO`, got `{}`", words.join(" ")))),
    }
}

fn list_cmd(ctx: &Ctx) -> R<i32> {
    let cfg = &ctx.cfg;
    let run = running(cfg, &ctx.home)?;
    let lists = list_repos(&cfg.state_dir, &repos_of(cfg, &run), now(), true)?;
    match (&run.tag, &run.commit) {
        (Some(t), _) => println!("in use: {t}{}", run.repo.as_ref().map(|r| format!(" ({r})")).unwrap_or_default()),  // fallback: a binary with no repository shows no repository name
        (None, c) => println!("in use: built from source, commit {}", c.as_deref().unwrap_or("unknown")),  // fallback: a build with no commit shows unknown in the message
    }
    for l in &lists {
        if let Some(e) = &l.error {
            println!("{}", error_line(&l.repo, e, l.offline_since));
        }
    }
    for r in rows_of(&cfg.update_repo, &lists) {
        let mark = if run.tag.as_deref() == Some(r.release.tag.as_str()) && run.repo.as_deref().is_none_or(|x| x == r.release.repo) { "*" } else { " " };
        let fork = if r.fork { format!("  [{}]", r.release.repo) } else { String::new() };
        println!("{mark} {:<24} {}  {}{fork}", r.release.tag, r.release.date, r.release.line);
    }
    Ok(0)
}

/// One line saying why `repo` has no fresh list: "offline" only when GitHub was not reached.
pub fn error_line(repo: &str, error: &str, since: Option<f64>) -> String {
    let at = since.map(hm).unwrap_or_default();  // fallback: no failure time shows an empty time in the message
    match error_kind(error) {
        "not_found" => format!("GitHub has no public releases for {repo} (not found; the repo may be private) [{error}]"),
        "http" => format!("GitHub answered with an error for {repo} since {at}: {error}"),
        _ => format!("offline since {at}: {error}"),
    }
}
