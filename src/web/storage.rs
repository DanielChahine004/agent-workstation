//! "How much storage am I taking up" for the Map (`GET /api/storage`): this PC from the scans the Machine tab already makes
//! ([`super::machine`]), the cluster from a `du` of the home folder on its machines.
//!
//! The cluster's machines are those `job run --on` would contact ([`on::load_machines`], so `never_on` holds). Machines whose home lies on
//! one network file system (by `df`'s source, not by name) share one disk, and one of them scans it. Only [`Keeper::pass`], run by a loop
//! of `job serve`, contacts a machine: once a day per disk at most, `du` at the lowest priority, only after that machine answered `df`.
//! [`Keeper::view`], what a page gets, reads the saved readings.

use super::machine;
use crate::core::config::Config;
use crate::core::state::{is_shadow, write_atomic, Mode, State};
use crate::core::testrun::{self, Outside};
use crate::core::{when, Error, Result};
use crate::run::on::{self, Machine, Reply};
use crate::run::preflight::Disks;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FILE: &str = "storage.json";

/// A size in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Bytes(pub u64);

/// A moment, in seconds since the epoch.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct At(pub f64);

impl At {
    fn age(self, now: At) -> f64 {
        now.0 - self.0
    }
}

/// A disk is scanned at most this often, and a machine that answered is asked again only after it.
pub const DAY_S: f64 = 86400.0;
/// A machine that did not answer is asked `df` again after this.
pub const UNREACHED_RETRY_S: f64 = 3600.0;
/// How often the loop looks whether anything is due.
pub const LOOP_S: u64 = 600;
/// The longest the remote `du` may run (the remote `timeout` kills it).
const DU_LIMIT_S: u64 = 1800;
const DF_LIMIT: Duration = Duration::from_secs(30);
/// File system types whose source names one disk wherever it is mounted.
const NETWORK_FS: [&str; 9] = ["nfs", "nfs4", "cifs", "smb3", "lustre", "gpfs", "beegfs", "ceph", "fuse.glusterfs"];

pub const DF_SCRIPT: &str = r#"df -P -B1 -T -- "$HOME""#;

/// The scan command: the home's own path first, then `du` at the lowest priority, NUL-separated.
pub fn du_script(depth: usize) -> String {
    format!(r#"printf '%s\0' "$HOME" && timeout {DU_LIMIT_S} nice -n 19 ionice -c 3 du -x -D --block-size=1 --max-depth={depth} --null -- "$HOME""#)
}

/// One `df` line: the file system holding the home.
#[derive(Debug, Clone, PartialEq)]
pub struct Df {
    pub source: String,
    pub fstype: String,
    pub total: Bytes,
    pub free: Bytes,
    pub mount: String,
}

impl Df {
    /// The disk this is, seen from `machine`: a network source is the same disk everywhere, any other belongs to its machine.
    pub fn key(&self, machine: &str) -> String {
        if NETWORK_FS.contains(&self.fstype.as_str()) {
            self.source.clone()
        } else {
            format!("{machine} {}", self.source)
        }
    }
}

pub fn parse_df(text: &str) -> Result<Df> {
    let bad = || Error::Other(format!("df printed no file system line: {}", text.lines().last().unwrap_or("nothing"))); // fallback: the words for empty output
    let f: Vec<&str> = text.lines().nth(1).ok_or_else(bad)?.split_whitespace().collect();
    if f.len() < 7 {
        return Err(bad());
    }
    let n = |x: &str| x.parse().map(Bytes).map_err(|e| Error::Other(format!("df printed the size {x:?}: {e}")));
    Ok(Df { source: f[0].into(), fstype: f[1].into(), total: n(f[2])?, free: n(f[4])?, mount: f[6..].join(" ") })
}

/// What the `du` of a home gave.
#[derive(Debug, Clone, PartialEq)]
pub struct Du {
    pub total: Bytes,
    /// Folders `du` could not read: the total lacks them.
    pub unreadable: u32,
    /// The home folder on that machine.
    pub home: String,
    /// Path under the home -> bytes.
    pub folders: BTreeMap<String, Bytes>,
}

pub fn parse_du_reply(r: &Reply) -> Result<Du> {
    let err = String::from_utf8_lossy(&r.stderr);
    let said = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no message"); // fallback: the words for an empty message
    let fail = |m: String| Err(Error::Other(m));
    match r.code {
        Some(0 | 1) => {}
        Some(124) => return fail(format!("du passed {} min and was stopped: no total", DU_LIMIT_S / 60)),
        Some(255) => return fail(format!("not reachable: {said}")),
        c => return fail(format!("du failed (exit {}): {said}", c.map_or_else(|| "by a signal".into(), |c| c.to_string()))), // fallback: no code means a signal killed it
    }
    let unreadable = err.lines().filter(|l| l.contains("cannot read directory") || l.contains("cannot access")).count() as u32;
    if r.code == Some(1) && unreadable == 0 {
        return fail(format!("du failed (exit 1): {said}"));
    }
    let out = String::from_utf8_lossy(&r.stdout);
    let (home, rows) = out.split_once('\0').ok_or_else(|| Error::Other(format!("du gave no home path: {said}")))?;
    let mut total = None;
    let mut folders = BTreeMap::new();
    for (path, n) in machine::parse_du(rows)? {
        match path.strip_prefix(home) {
            Some("") => total = Some(Bytes(n)),
            Some(rest) if rest.starts_with('/') => {
                folders.insert(rest[1..].to_string(), Bytes(n));
            }
            _ => return fail(format!("du printed a path outside the home: {path}")),
        }
    }
    let total = total.ok_or_else(|| Error::Other(format!("du printed no total: {said}")))?;
    Ok(Du { total, unreadable, home: home.to_string(), folders })
}

/// The machine's working root as the machine list writes it, without the words for the home in front.
fn under_home(root: &str) -> &str {
    let r = root.trim_end_matches('/');
    // fallback: a root without either word is taken as written (relative to the home, or absolute)
    r.strip_prefix("~").or_else(|| r.strip_prefix("$HOME")).unwrap_or(r).trim_start_matches('/')
}

/// The levels `du` must list to see the code folders of the environments under `root`.
fn depth(root: &str) -> usize {
    under_home(root).split('/').filter(|p| !p.is_empty()).count() + 2
}

/// The workstation's folders under `root`, and the rest of the home. None: the root is not in the home, so nothing is split.
fn breakdown(du: &Du, root: &str) -> Option<Vec<Part>> {
    let rel = match root.strip_prefix(&du.home) {
        Some(r) => r.trim_matches('/'),
        None if root.starts_with('/') => return None,
        None => under_home(root),
    };
    let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
    // fallback: a root that is not there holds nothing
    let whole = if rel.is_empty() { du.total.0 } else { du.folders.get(rel).map_or(0, |b| b.0) };
    let (mut envs, mut code) = (0, 0);
    for (path, b) in &du.folders {
        let Some(tail) = path.strip_prefix(&prefix) else { continue };
        let parts: Vec<&str> = tail.split('/').collect();
        match parts.as_slice() {
            [e] if e.starts_with("env_") => envs += b.0,
            [e, "code"] if e.starts_with("env_") => code += b.0,
            _ => {}
        }
    }
    let part = |label: &str, n: u64| Part { label: label.into(), bytes: Bytes(n) };
    Some(vec![
        part("environments", envs.saturating_sub(code)),
        part("code copies", code),
        part("results, run folders", whole.saturating_sub(envs)),
        part("rest of your files", du.total.0.saturating_sub(whole)),
    ])
}

/// How a remote command is run (the real one is `ssh`, tests give their own).
pub trait Runner: Send + Sync {
    fn call(&self, m: &Machine, script: &str, limit: Duration) -> Result<Reply>;
}

/// `ssh` through the runner of `job run --on`, on connections of its own (they outlive no job and take none down).
pub struct Ssh;

impl Runner for Ssh {
    fn call(&self, m: &Machine, script: &str, limit: Duration) -> Result<Reply> {
        let mut words = vec!["ssh"];
        words.extend(on::SSH_OWN_OPTS);
        on::ssh_run(&words, m, script, vec![], limit)
    }
}

/// The user's bytes on a disk, as last measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Yours {
    pub bytes: Bytes,
    pub at: At,
    /// Folders left out because they could not be read; above 0 the figure is partial.
    pub unreadable: u32,
}

/// One line of a disk's breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub label: String,
    pub bytes: Bytes,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    /// The mount point `df` names.
    pub label: String,
    /// The machines that see it.
    pub members: Vec<String>,
    pub total: Bytes,
    pub free: Bytes,
    /// When `total` and `free` were read.
    pub read: At,
    /// When a `du` was last started here.
    pub tried: Option<At>,
    pub scanned_by: Option<String>,
    /// The scanning machine's working root; None when it is not in the home.
    pub root: Option<String>,
    pub yours: Option<Yours>,
    pub folders: Vec<Part>,
    /// Why the last scan gave no figure.
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    /// The key of its disk; None: never answered.
    pub disk: Option<String>,
    pub tried: At,
    /// Why the last `df` failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Cache {
    pub machines: BTreeMap<String, Seen>,
    pub disks: BTreeMap<String, Disk>,
    /// Why no machine can be contacted (the machine list is refused).
    pub error: Option<String>,
}

pub struct Keeper {
    pub file: PathBuf,
    pub machines_file: PathBuf,
    pub never_on: Vec<String>,
    pub runner: Box<dyn Runner>,
}

impl Keeper {
    /// The saved readings; none before the first pass.
    pub fn load(&self) -> Result<Cache> {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Cache::default()),
            Err(e) => return Err(Error::io("read", &self.file, e)),
        };
        serde_json::from_str(&text).map_err(|e| Error::Other(format!("{} is not a storage reading: {e}", self.file.display())))
    }

    fn save(&self, c: &Cache) -> Result<()> {
        write_atomic(&self.file, &serde_json::to_vec(c).expect("JSON serialises"), Mode::Default)
    }

    /// The saved readings, for a page. Runs nothing.
    pub fn view(&self) -> Result<Cache> {
        self.load()
    }

    /// One look of the loop: ask what is due. Returns whether a machine was contacted.
    pub fn pass(&self, now: At) -> Result<bool> {
        // no machine list is no cluster (every fresh install)
        if !self.machines_file.try_exists().map_err(|e| Error::io("stat", &self.machines_file, e))? {
            return Ok(false);
        }
        // a damaged file stops here: starting afresh would scan again at once
        let mut c = self.load()?;
        let machines = match on::load_machines(&self.machines_file, &self.never_on) {
            Ok(m) => m,
            Err(e) => {
                c.error = Some(e.to_string());
                self.save(&c)?;
                return Ok(false);
            }
        };
        c.error = None;
        c.machines.retain(|n, _| machines.iter().any(|m| &m.name == n));
        let due: Vec<&Machine> = machines
            .iter()
            .filter(|m| c.machines.get(&m.name).is_none_or(|s| s.tried.age(now) >= if s.error.is_some() { UNREACHED_RETRY_S } else { DAY_S }))
            .collect();
        if due.is_empty() {
            return Ok(false);
        }
        let mut answered: BTreeMap<String, &Machine> = BTreeMap::new();
        for m in due {
            match self.df(m) {
                Ok(df) => {
                    let key = df.key(&m.name);
                    let d = c.disks.entry(key.clone()).or_insert_with(|| Disk { label: String::new(), members: vec![], total: df.total, free: df.free, read: now, tried: None, scanned_by: None, root: None, yours: None, folders: vec![], note: None });
                    (d.label, d.total, d.free, d.read) = (df.mount, df.total, df.free, now);
                    c.machines.insert(m.name.clone(), Seen { disk: Some(key.clone()), tried: now, error: None });
                    answered.entry(key).or_insert(m);
                }
                Err(e) => {
                    let disk = c.machines.get(&m.name).and_then(|s| s.disk.clone());
                    c.machines.insert(m.name.clone(), Seen { disk, tried: now, error: Some(e.to_string()) });
                }
            }
        }
        let seen = &c.machines;
        c.disks.retain(|key, d| {
            d.members = seen.iter().filter(|(_, s)| s.disk.as_ref() == Some(key)).map(|(n, _)| n.clone()).collect();
            !d.members.is_empty()
        });
        self.save(&c)?;
        for (key, m) in answered {
            let d = c.disks.get_mut(&key).expect("an answered machine is a member of its disk");
            if d.tried.is_some_and(|t| t.age(now) < DAY_S) {
                continue;
            }
            // stamped before the scan, so a restart during it does not start another
            (d.tried, d.scanned_by) = (Some(now), Some(m.name.clone()));
            self.save(&c)?;
            let r = self.runner.call(m, &du_script(depth(&m.root)), Duration::from_secs(DU_LIMIT_S + 60)).and_then(|r| parse_du_reply(&r));
            let d = c.disks.get_mut(&key).expect("still there");
            match r {
                Ok(du) => {
                    d.yours = Some(Yours { bytes: du.total, at: now, unreadable: du.unreadable });
                    let parts = breakdown(&du, &m.root);
                    d.root = parts.is_some().then(|| m.root.clone());
                    d.folders = parts.unwrap_or_default(); // fallback: not silent: `root` None, which the page says
                    d.note = None;
                }
                Err(e) => d.note = Some(e.to_string()),
            }
            self.save(&c)?;
        }
        Ok(true)
    }

    fn df(&self, m: &Machine) -> Result<Df> {
        let r = self.runner.call(m, DF_SCRIPT, DF_LIMIT).map_err(|e| Error::Other(format!("not reachable: {e}")))?;
        let said = String::from_utf8_lossy(&r.stderr).trim().to_string();
        match r.code {
            Some(0) => parse_df(&String::from_utf8_lossy(&r.stdout)),
            Some(255) => Err(Error::Other(format!("not reachable: {said}"))),
            c => Err(Error::Other(format!("df failed (exit {c:?}): {said}"))),
        }
    }
}

// ---------------------------------------------------------------- this PC

/// A drive other than the main one: how full, owner not split.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Volume {
    pub name: String,
    pub total: Bytes,
    pub free: Bytes,
}

/// A workstation folder; `bytes` None with no `why`: there, but under the scan's floor.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Folder {
    pub label: String,
    pub bytes: Option<Bytes>,
    /// Why the folder cannot be read.
    pub why: Option<String>,
}

/// A drive that is there and cannot be read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unread {
    pub name: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pc {
    pub name: String,
    pub total: Bytes,
    pub free: Bytes,
    pub yours: Option<Bytes>,
    /// When the oldest scan behind `yours` and the parts ended.
    pub at: Option<At>,
    /// Why there is no `yours`.
    pub why: Option<String>,
    pub parts: Vec<Part>,
    pub folders: Vec<Folder>,
    pub others: Vec<Volume>,
    pub unreadable: Vec<Unread>,
    /// Folders the scans behind `yours` could not read: above 0 the figure is partial.
    pub partial: u64,
}

/// The saved scans of this PC.
pub struct Scans<'a> {
    /// `du.json`.
    pub du: Option<&'a Value>,
    /// `windu-<X>.json` of the main drive.
    pub windows: Option<&'a Value>,
}

/// The drive the bar is of: C:, else the first; none on a plain Linux or Mac, where it is the root file system.
pub fn main_drive(d: &Disks) -> Option<&str> {
    d.volumes.iter().find(|v| v.name == "C:").or_else(|| d.volumes.first()).map(|v| v.name.as_str()) // fallback: a PC with no C: shows its first drive
}

/// `du.json`'s size of the folder `path`, which must lie under `du_root`.
fn du_of(du: &Value, du_root: &Path, path: &Path) -> Result<Option<u64>> {
    let rel = path.strip_prefix(du_root).map_err(|_| Error::Other(format!("{} is not under the scanned {}", path.display(), du_root.display())))?;
    let key = format!("/{}", rel.display());
    let entries = du["entries"].as_array().ok_or_else(|| Error::Other("du.json has no `entries`".into()))?;
    Ok(entries.iter().find(|e| e[0].as_str() == Some(&key)).and_then(|e| e[1].as_u64()))
}

fn time_of(v: &Value, what: &str) -> Result<At> {
    v["t"].as_f64().map(At).ok_or_else(|| Error::Other(format!("{what} has no time `t`")))
}

/// This PC's bar and breakdown from the live disk figures and the saved scans. `folders`: the workstation's own, those that exist.
pub fn pc(d: &Disks, scans: &Scans, du_root: &Path, home: &Path, folders: &[PathBuf]) -> Result<Pc> {
    let main = main_drive(d);
    let (name, total, free) = match d.volumes.iter().find(|v| Some(v.name.as_str()) == main) {
        Some(v) => (v.name.clone(), v.total, v.free),
        None => ("/".to_string(), d.wsl.total, d.wsl.free),
    };
    let home_bytes = match scans.du {
        Some(du) => du_of(du, du_root, home)?,
        None => None,
    };
    let du_at = scans.du.map(|du| time_of(du, "du.json")).transpose()?;
    let mut out = Pc { name, total: Bytes(total), free: Bytes(free), yours: None, at: None, why: None, parts: vec![], folders: vec![], others: d.volumes.iter().filter(|v| Some(v.name.as_str()) != main).map(|v| Volume { name: v.name.clone(), total: Bytes(v.total), free: Bytes(v.free) }).collect(), unreadable: d.unreadable.iter().map(|(n, e)| Unread { name: n.clone(), why: e.clone() }).collect(), partial: 0 };
    let part = |label: &str, n: u64| Part { label: label.into(), bytes: Bytes(n) };
    let linux = |out: &mut Pc| {
        if let Some(h) = home_bytes {
            out.parts.push(part("\u{b7} your Linux home", h));
            if let Some(rest) = d.wsl.used.checked_sub(h) {
                out.parts.push(part("\u{b7} rest of Linux", rest));
            }
        }
    };
    if main.is_none() {
        out.yours = home_bytes.map(Bytes);
        out.at = du_at;
        linux(&mut out);
    } else {
        // the disk file of WSL, when it lies on this drive
        let image = d.wsl.image.filter(|_| d.wsl.image_drive.as_deref() == main);
        if let Some(i) = image {
            out.parts.push(part("Linux disk file", i));
            linux(&mut out);
            if let Some(empty) = i.checked_sub(d.wsl.used) {
                out.parts.push(part("\u{b7} empty, still held", empty));
            }
        }
        if let Some(w) = scans.windows {
            let kids = w["tree"]["c"].as_array().ok_or_else(|| Error::Other("the Windows drive scan has no `tree`".into()))?;
            if let Some(users) = kids.iter().find(|k| k["n"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("users"))) {
                let users = users["s"].as_u64().ok_or_else(|| Error::Other("the Windows drive scan gives Users no size".into()))?;
                let inside = d.wsl.image_path.as_ref().is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().split('/').nth(3) == Some("users"));
                let files = match image {
                    Some(i) if inside => users.checked_sub(i),
                    _ => Some(users),
                };
                match files {
                    Some(f) => {
                        out.parts.push(part("Windows user files", f));
                        out.yours = Some(Bytes(f + image.unwrap_or(0))); // fallback: a drive without the disk file holds none of it
                        out.at = Some(time_of(w, "the Windows drive scan")?);
                        if let (Some(a), Some(b), false) = (out.at, du_at, out.parts.is_empty()) {
                            out.at = Some(if b < a { b } else { a });
                        }
                    }
                    None => out.why = Some("the Linux disk file has grown past the last Windows scan".into()),
                }
            } else {
                out.why = Some("the drive scan shows no Users folder".into());
            }
        }
    }
    // a disk file that was looked for and could not be read is not a disk file that is not there
    if let (Some(_), None, Some((path, why))) = (main, d.wsl.image, d.image_problems.first()) {
        out.yours = None;
        out.why = Some(format!("the Linux disk file was not read: {path}: {why}"));
    }
    if out.yours.is_some_and(|y| y.0 > total.saturating_sub(free)) {
        out.why = Some("the last scan is larger than what the disk now holds".into());
        out.yours = None;
    }
    if out.yours.is_none() && out.why.is_none() {
        out.why = Some("not measured yet".into());
    }
    if let Some(du) = scans.du {
        for f in folders {
            let label = match f.strip_prefix(home) {
                Ok(r) => format!("~/{}", r.display()),
                // fallback: a folder outside the home is named in full
                Err(_) => f.display().to_string(),
            };
            let why = std::fs::read_dir(f).err().filter(|e| e.kind() != std::io::ErrorKind::NotFound).map(|e| e.to_string());
            let bytes = if why.is_none() && f.starts_with(du_root) { du_of(du, du_root, f)?.map(Bytes) } else { None };
            out.folders.push(Folder { label, bytes, why });
        }
    }
    if out.yours.is_some() {
        for (scan, what) in [(scans.du, "du.json"), (scans.windows, "the Windows drive scan")] {
            // the Windows scan counts only where there is a Windows drive
            if let Some(v) = scan.filter(|_| main.is_some() || what == "du.json") {
                out.partial += v["unreadable"].as_u64().ok_or_else(|| Error::Other(format!("{what} has no count `unreadable`")))?;
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- the server

fn keeper(cfg: &Config, state: &State) -> Keeper {
    Keeper { file: state.dir().join(FILE), machines_file: cfg.machines_file.clone(), never_on: cfg.never_on.clone(), runner: Box::new(Ssh) }
}

/// The loop that keeps the cluster's readings: not in shadow mode, not in a test run, not in a test server (port 0).
pub fn start_loop(cfg: &Config, state: &State, port: u16) -> Result<()> {
    if is_shadow() || port == 0 || !testrun::allowed(Outside::Disks) {
        return Ok(());
    }
    let k = keeper(cfg, state);
    std::thread::Builder::new()
        .name("storage".into())
        .spawn(move || loop {
            if let Err(e) = k.pass(At(when::now())) {
                eprintln!("job serve: storage: {e}");
            }
            std::thread::sleep(Duration::from_secs(LOOP_S));
        })
        .map_err(|e| Error::Other(format!("cannot start the storage thread: {e}")))?;
    Ok(())
}

/// The version of `GET /api/storage`'s answer: the saved files and the disks, to the GB (so a busy disk is not a new answer each poll).
pub fn version_inputs(d: &Disks, state: &State) -> Result<String> {
    let mut files = vec![state.dir().join(FILE), state.dir().join("du.json")];
    if let Some(l) = main_drive(d) {
        files.push(state.dir().join(format!("windu-{}.json", &l[..1])));
    }
    let mut out = String::new();
    for f in files {
        match std::fs::metadata(&f) {
            Ok(m) => out += &format!("{:?} {};", m.modified().map_err(|e| Error::io("stat", &f, e))?, m.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => out += "-;",
            Err(e) => return Err(Error::io("stat", &f, e)),
        }
    }
    for v in &d.volumes {
        out += &format!("{} {} {};", v.name, v.total, v.free >> 30);
    }
    out += &format!("{:?} {} {:?} {:?}", d.wsl.image.map(|i| i >> 30), d.wsl.used >> 30, d.unreadable, d.image_problems);
    Ok(out)
}

/// `GET /api/storage`: this PC and the cluster's saved readings. Contacts nothing and scans nothing.
pub fn answer(cfg: &Config, state: &State, home: &Path, storage: &Arc<machine::Storage>) -> Result<Value> {
    let d = storage.disks()?;
    let du = storage.du_info()?;
    let windows = match main_drive(&d) {
        Some(l) => storage.windu_load(l)?,
        None => None,
    };
    let folders: Vec<PathBuf> = [cfg.opt_root.join("jobs"), cfg.backups_dir.clone()].into_iter().filter(|f| f.is_dir()).collect();
    let pc = pc(&d, &Scans { du: du.as_ref(), windows: windows.as_ref() }, &cfg.du_root, home, &folders)?;
    // reading the list contacts nothing; a refused list counts as listed, so the Map shows why nothing is measured
    let listed = cfg.machines_file.is_file()
        && match on::load_machines(&cfg.machines_file, &cfg.never_on) {
            Ok(m) => !m.is_empty(),
            Err(_) => true, // fallback: not silent: the loop records why in `cluster.error`, which the Map shows
        };
    Ok(serde_json::json!({"pc": pc, "machines_listed": listed, "cluster": keeper(cfg, state).view()?}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use std::sync::{Arc, Mutex};

    const GB: u64 = 1 << 30;

    fn reply(code: i32, out: &str, err: &str) -> Reply {
        Reply { code: Some(code), stdout: out.as_bytes().to_vec(), stderr: err.as_bytes().to_vec() }
    }

    /// `df -P -T` as coreutils prints it.
    fn df_text(source: &str, fstype: &str, total: u64, free: u64) -> String {
        format!("Filesystem Type 1-blocks Used Available Capacity Mounted on\n{source} {fstype} {total} {} {free} 92% /share\n", total - free)
    }

    const DU: &str = "/home/u\0\
        17\t/home/u/work/env_a/code\0\
        100\t/home/u/work/env_a\0\
        40\t/home/u/work/proj\0\
        150\t/home/u/work\0\
        400\t/home/u\0";

    #[derive(Clone, Default)]
    struct Fake {
        /// (machine, script) of every call.
        calls: Arc<Mutex<Vec<(String, String)>>>,
        down: Arc<Mutex<Vec<String>>>,
        du: Arc<Mutex<Option<(i32, String)>>>,
    }

    impl Runner for Fake {
        fn call(&self, m: &Machine, script: &str, _: Duration) -> Result<Reply> {
            self.calls.lock().unwrap().push((m.name.clone(), script.to_string()));
            if self.down.lock().unwrap().contains(&m.name) {
                return Ok(reply(255, "", "ssh: connect to host: No route to host"));
            }
            if script == DF_SCRIPT {
                // `solo` has a local disk with the same source name as `spare`'s
                let (src, ty) = match m.name.as_str() {
                    "solo" | "spare" => ("/dev/sda1", "ext4"),
                    _ => ("filer:/export/home", "nfs4"),
                };
                return Ok(reply(0, &df_text(src, ty, 1000, 80), ""));
            }
            let (code, err) = self.du.lock().unwrap().clone().unwrap_or((0, String::new()));
            Ok(reply(code, if code == 124 { "/home/u\0" } else { DU }, &err))
        }
    }

    fn keeper(names: &[&str], never_on: &[&str]) -> (Keeper, Fake) {
        let dir = scratch("storage");
        let list = dir.join("machines.toml");
        let text: String = names.iter().map(|n| format!("[{n}]\nssh = \"{n}\"\nroot = \"~/work\"\n")).collect();
        std::fs::write(&list, text).unwrap();
        let fake = Fake::default();
        let k = Keeper { file: dir.join("storage.json"), machines_file: list, never_on: never_on.iter().map(|s| s.to_string()).collect(), runner: Box::new(fake.clone()) };
        (k, fake)
    }

    fn dus(f: &Fake) -> Vec<String> {
        f.calls.lock().unwrap().iter().filter(|c| c.1 != DF_SCRIPT).map(|c| c.0.clone()).collect()
    }

    #[test]
    fn df_is_read_by_its_columns() {
        let d = parse_df(&df_text("filer:/export/home", "nfs4", 5 * GB, GB)).unwrap();
        assert_eq!(d, Df { source: "filer:/export/home".into(), fstype: "nfs4".into(), total: Bytes(5 * GB), free: Bytes(GB), mount: "/share".into() });
        assert!(parse_df("df: /home/u: Stale file handle\n").is_err());
    }

    #[test]
    fn du_gives_the_total_the_folders_and_the_unreadable_count() {
        let d = parse_du_reply(&reply(1, DU, "du: cannot read directory '/home/u/x': Permission denied\ndu: cannot access '/home/u/y': Permission denied\n")).unwrap();
        assert_eq!((d.total, d.unreadable), (Bytes(400), 2));
        assert_eq!(d.folders.get("work/env_a/code"), Some(&Bytes(17)));
        assert!(parse_du_reply(&reply(124, "/home/u\0", "")).unwrap_err().to_string().contains("30 min"));
        assert!(parse_du_reply(&reply(1, "/home/u\0", "du: boom")).is_err());
        assert!(parse_du_reply(&reply(127, "/home/u\0", "nice: not found")).unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn one_network_disk_is_one_disk_and_is_scanned_once_by_one_machine() {
        let (k, f) = keeper(&["alpha", "beta", "solo", "spare"], &[]);
        assert!(k.pass(At(1000.0)).unwrap());
        let c = k.view().unwrap();
        assert_eq!(c.disks.len(), 3, "the shared one, and each local /dev/sda1 its own");
        let shared = &c.disks["filer:/export/home"];
        assert_eq!((shared.members.clone(), shared.total, shared.free), (vec!["alpha".to_string(), "beta".to_string()], Bytes(1000), Bytes(80)));
        assert_eq!(shared.yours, Some(Yours { bytes: Bytes(400), at: At(1000.0), unreadable: 0 }));
        assert_eq!(dus(&f), ["alpha", "solo", "spare"], "no du on beta");
        let part = |label: &str| shared.folders.iter().find(|p| p.label.contains(label)).map(|p| p.bytes);
        assert_eq!((part("environments"), part("code copies"), part("results"), part("rest")), (Some(Bytes(83)), Some(Bytes(17)), Some(Bytes(50)), Some(Bytes(250))));
    }

    #[test]
    fn a_disk_is_scanned_once_a_day_and_never_by_a_page_view() {
        let (k, f) = keeper(&["alpha"], &[]);
        for _ in 0..3 {
            k.view().unwrap();
        }
        assert!(f.calls.lock().unwrap().is_empty(), "a view contacts nothing");
        k.pass(At(1000.0)).unwrap();
        assert!(!k.pass(At(1000.0 + DAY_S - 1.0)).unwrap());
        assert_eq!(dus(&f).len(), 1);
        k.view().unwrap();
        assert_eq!(f.calls.lock().unwrap().len(), 2);
        k.pass(At(1000.0 + DAY_S)).unwrap();
        assert_eq!(dus(&f).len(), 2);
    }

    #[test]
    fn a_machine_marked_never_on_gets_no_command() {
        let (k, f) = keeper(&["alpha", "banned"], &["banned"]);
        k.pass(At(1000.0)).unwrap();
        assert!(f.calls.lock().unwrap().is_empty(), "the list is refused as `job run --on` refuses it");
        assert!(k.view().unwrap().error.unwrap().contains("never allowed"));
    }

    #[test]
    fn an_unreachable_machine_is_said_gets_no_du_and_is_asked_again_in_an_hour() {
        let (k, f) = keeper(&["alpha"], &[]);
        f.down.lock().unwrap().push("alpha".into());
        k.pass(At(1000.0)).unwrap();
        let c = k.view().unwrap();
        assert!(c.machines["alpha"].error.as_deref().unwrap().contains("not reachable"));
        assert!(c.disks.is_empty() && dus(&f).is_empty());
        assert!(!k.pass(At(1000.0 + UNREACHED_RETRY_S - 1.0)).unwrap());
        f.down.lock().unwrap().clear();
        k.pass(At(1000.0 + UNREACHED_RETRY_S)).unwrap();
        assert_eq!(dus(&f), ["alpha"]);
    }

    #[test]
    fn a_failed_scan_keeps_the_old_figure_with_its_time_and_says_why() {
        let (k, f) = keeper(&["alpha"], &[]);
        k.pass(At(1000.0)).unwrap();
        *f.du.lock().unwrap() = Some((124, String::new()));
        k.pass(At(1000.0 + DAY_S)).unwrap();
        let d = k.view().unwrap().disks["filer:/export/home"].clone();
        assert_eq!(d.yours.unwrap().at, At(1000.0));
        assert!(d.note.unwrap().contains("30 min"));
    }

    #[test]
    fn before_any_scan_there_is_no_figure_and_the_cache_survives_a_restart() {
        let (k, _f) = keeper(&["alpha"], &[]);
        assert_eq!(k.view().unwrap(), Cache::default());
        k.pass(At(1000.0)).unwrap();
        let again = Keeper { file: k.file.clone(), machines_file: k.machines_file.clone(), never_on: vec![], runner: Box::new(Fake::default()) };
        assert_eq!(again.view().unwrap(), k.view().unwrap());
        std::fs::write(&k.file, "{").unwrap();
        assert!(k.view().unwrap_err().to_string().contains("storage.json"));
    }

    fn disks(image: Option<u64>) -> Disks {
        let v = |n: &str, total, free| crate::run::preflight::Volume { name: n.into(), total, free };
        Disks {
            volumes: vec![v("C:", 952, 30), v("D:", 446, 313)],
            unreadable: vec![],
            image_problems: vec![],
            wsl: crate::run::preflight::Wsl { used: 535, total: 1000, free: 465, image, image_drive: image.map(|_| "C:".into()), image_path: image.map(|_| "/mnt/c/Users/u/AppData/x.vhdx".into()) },
        }
    }

    #[test]
    fn this_pc_is_the_disk_file_and_the_windows_users_once() {
        let du = serde_json::json!({"t": 50.0, "entries": [["/", 540], ["/home/u", 497], ["/home/u/tools/jobs", 8]], "unreadable": 2});
        let win = serde_json::json!({"t": 90.0, "unreadable": 3, "tree": {"n": "C:", "s": 900, "c": [{"n": "Users", "s": 744}, {"n": "Windows", "s": 40}]}});
        let folders = [PathBuf::from("/home/u/tools/jobs"), PathBuf::from("/home/u/backups")];
        let p = pc(&disks(Some(621)), &Scans { du: Some(&du), windows: Some(&win) }, Path::new("/"), Path::new("/home/u"), &folders).unwrap();
        assert_eq!((p.name.as_str(), p.total, p.free, p.yours, p.at), ("C:", Bytes(952), Bytes(30), Some(Bytes(744)), Some(At(50.0))));
        let parts: Vec<u64> = p.parts.iter().map(|x| x.bytes.0).collect();
        assert_eq!(parts, [621, 497, 38, 86, 123]);
        assert_eq!(p.folders, [Folder { label: "~/tools/jobs".into(), bytes: Some(Bytes(8)), why: None }, Folder { label: "~/backups".into(), bytes: None, why: None }]);
        assert_eq!(p.partial, 5, "2 folders du could not read and 3 the Windows scan could not");
        assert_eq!(p.others, [Volume { name: "D:".into(), total: Bytes(446), free: Bytes(313) }]);
    }

    #[test]
    fn this_pc_with_no_scan_says_not_measured_and_gives_no_figure() {
        let p = pc(&disks(Some(621)), &Scans { du: None, windows: None }, Path::new("/"), Path::new("/home/u"), &[]).unwrap();
        assert_eq!((p.yours, p.at, p.why.as_deref()), (None, None, Some("not measured yet")));
        let win = serde_json::json!({"t": 90.0, "unreadable": 0, "tree": {"c": [{"n": "Users", "s": 951}]}});
        let p = pc(&disks(None), &Scans { du: None, windows: Some(&win) }, Path::new("/"), Path::new("/home/u"), &[]).unwrap();
        assert_eq!(p.yours, None);
        assert!(p.why.unwrap().contains("larger than"));
    }

    #[test]
    fn a_drive_or_folder_that_cannot_be_read_is_listed_with_its_cause() {
        let mut d = disks(Some(621));
        d.unreadable = vec![("F:".into(), "statvfs failed: made up".into())];
        // a file where a folder is listed cannot be read as one
        let file = scratch("storage-folder").join("not-a-folder");
        std::fs::write(&file, "x").unwrap();
        let du = serde_json::json!({"t": 50.0, "entries": [["/", 540]], "unreadable": 0});
        let p = pc(&d, &Scans { du: Some(&du), windows: None }, Path::new("/"), Path::new("/home/u"), &[file]).unwrap();
        assert_eq!(p.unreadable, [Unread { name: "F:".into(), why: "statvfs failed: made up".into() }]);
        assert!(p.folders[0].bytes.is_none() && p.folders[0].why.is_some(), "{:?}", p.folders);
    }

    #[test]
    fn a_disk_file_that_cannot_be_read_gives_no_figure_and_says_why() {
        let mut d = disks(None);
        d.image_problems = vec![("/mnt/c/Users/u/AppData".into(), "permission denied (made up)".into())];
        let win = serde_json::json!({"t": 90.0, "unreadable": 0, "tree": {"c": [{"n": "Users", "s": 700}]}});
        let p = pc(&d, &Scans { du: None, windows: Some(&win) }, Path::new("/"), Path::new("/home/u"), &[]).unwrap();
        assert_eq!(p.yours, None);
        assert!(p.why.unwrap().contains("permission denied (made up)"));
    }
}
