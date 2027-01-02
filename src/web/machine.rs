//! Storage views of the Machine tab (job.py 2310-3080): the disks block of the status, the folder-size scan of the WSL disk (`du`),
//! the Windows drive scans (`winscan.py` on the Windows Python), the disk tree, and the Workspaces view.
//!
//! Flow: a loop per scan (`du` every 6 h, each Windows drive every 6 h or when asked) writes `du.json` and `windu-<X>.json` in
//! the state folder; the sampler reads them, with the file system's free space, into `machine.disks`; `/api/disk-tree` joins a
//! drive's scan with the WSL tree; `/api/workspaces` joins folder facts with `du` sizes. Every command goes through [`Scanner`],
//! so tests never run `du`, a Windows Python, or a scan of a real drive. With `--shadow` no loop starts and nothing is written:
//! the files Python wrote are read as they are.

use crate::core::testrun::{self, Outside};
use super::winscan;
use super::workspaces::{self, RootFacts, RootSpec};
use crate::cli::ctx::Ctx;
use crate::core::config::Config;
use crate::core::fallback;
use crate::core::state::{is_shadow, write_atomic, Mode, State};
use crate::core::{when, Error, Result};
use crate::run::diskwarn;
use crate::run::preflight::{read_disks, Disks};
use crate::run::proc;
use rustix::fs::{flock, FlockOperation};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

/// A `du` scan older than this is made again.
pub const DU_MAX_AGE_S: f64 = 6.0 * 3600.0;
/// Folders under this size are left out of a `du` scan (`/` always stays).
const DU_FLOOR: u64 = 256 << 20;
/// How long the disks reading is reused; after a failed read, how soon the next try is.
pub const DISK_EVERY_S: f64 = 30.0;
const DISK_RETRY_S: f64 = 5.0;
/// A Windows drive scan older than this is made again; after a failed scan, how long to wait before the next try.
pub const WINDU_MAX_AGE_S: f64 = 6.0 * 3600.0;
pub const WINDU_RETRY_S: f64 = 1800.0;
/// How often the two loops look.
pub const LOOP_S: f64 = 600.0;
/// Workspace facts and folder sizes are reused this long; after a failed scan, how soon the next try is.
const WS_TTL_S: f64 = 300.0;
const SIZES_TTL_S: f64 = 1800.0;
const SCAN_RETRY_S: f64 = 300.0;
/// The longest a `du` of one folder tree may run.
const DU_LIMIT: Duration = Duration::from_secs(3600);

/// What runs outside the process. Tests give their own.
pub trait Scanner: Send + Sync {
    /// stdout and stderr of `du -x -B1 --max-depth=4 <du_root>` at idle priority (output NUL-separated: `size<TAB>path<NUL>`).
    fn du_root(&self) -> Result<(String, String)>;
    /// The same for one folder and one level (`--max-depth=1`).
    fn du_folders(&self, dir: &Path) -> Result<(String, String)>;
    /// winscan's JSON for one drive root (`C:\`); `pin` is a Windows path kept in the tree; `progress` gets the bytes counted so far.
    fn windows(&self, drive_root: &str, pin: Option<&str>, progress: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>>;
}

/// The real commands.
pub struct SystemScanner {
    win_python: Option<String>,
    du_root: PathBuf,
    found: Mutex<Option<String>>,
}

impl SystemScanner {
    pub fn new(cfg: &Config) -> Self {
        SystemScanner { win_python: cfg.win_python.clone(), du_root: cfg.du_root.clone(), found: Mutex::new(None) }
    }

    fn du(args: &[&str], dir: &str) -> Result<(String, String)> {
        let o = proc::run(Command::new("nice").args(["-n", "19", "ionice", "-c3", "du", "-B1", "--null"]).args(args).arg(dir).current_dir("/"), Some(DU_LIMIT))?;
        // `du` exits 1 when a folder was unreadable but still prints the rest: the caller judges the output. A `du` that was killed
        // (the memory limit of a job, say) printed only part of the tree.
        if o.code.is_none() {
            return Err(Error::Other(format!("du of {dir} was killed by a signal (out of memory?): {}", first_line(&o.stderr))));
        }
        Ok((o.stdout, o.stderr))
    }

    /// Does this Python run, and is it 3.8 or newer?
    fn works(py: &str) -> std::result::Result<bool, Error> {
        let o = proc::run(Command::new(crate::core::testrun::program(py).map_err(Error::Other)?).args(["-I", "-c", "import sys; print(sys.version_info >= (3, 8))"]), Some(Duration::from_secs(20)))?;
        Ok(o.stdout.trim() == "True")
    }

    /// The Windows Python: the configured one, else the first that works under `/mnt/<drive>/Users/*` (job.py `win_python`).
    pub(crate) fn python(&self) -> Result<String> {
        let mut memo = self.found.lock().expect("python lock");
        if let Some(p) = &*memo {
            return Ok(p.clone());
        }
        if let Some(p) = &self.win_python {
            if !Self::works(p)? {
                return Err(Error::Other(format!("win_python {p} does not report Python 3.8 or newer")));
            }
            *memo = Some(p.clone());
            return Ok(p.clone());
        }
        let mut cands: Vec<PathBuf> = Vec::new();
        let drives = mnt_drive_dirs()?;
        let users: Vec<PathBuf> = drives.iter().flat_map(|d| list_dirs(&d.join("Users"))).collect();
        cands.extend(users.iter().map(|u| u.join(".pixi/bin/python.exe")));
        let mut progs: Vec<PathBuf> = users
            .iter()
            .flat_map(|u| list_dirs(&u.join("AppData/Local/Programs/Python")))
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Python3")))
            .map(|p| p.join("python.exe"))
            .collect();
        progs.sort();
        progs.reverse();
        cands.extend(progs);
        for c in cands.into_iter().filter(|c| c.is_file()) {
            let c = c.display().to_string();
            // a candidate that cannot run or answers wrongly is passed over: this is a search for the first that works
            if matches!(Self::works(&c), Ok(true)) {
                *memo = Some(c.clone());
                return Ok(c);
            }
        }
        Err(Error::Other("no working python.exe found on Windows".into()))
    }
}

fn utf8(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| Error::Config(format!("du_root {} is not UTF-8", p.display())))
}

/// `du`'s paths with the scanned folder written as `/`, the shape `du.json` has for the whole disk.
fn from_root(rows: Vec<(String, u64)>, root: &str) -> Result<Vec<(String, u64)>> {
    let under = root.trim_end_matches('/');
    rows.into_iter()
        .map(|(p, n)| match p.strip_prefix(under) {
            Some("") => Ok(("/".to_string(), n)),
            Some(rest) if rest.starts_with('/') => Ok((rest.to_string(), n)),
            _ => Err(Error::Other(format!("du of {root} printed a path outside it: {p}"))),
        })
        .collect()
}

/// The folders `/mnt/<one lowercase letter>`; no `/mnt` means no drives.
fn mnt_drive_dirs() -> Result<Vec<PathBuf>> {
    let mnt = Path::new("/mnt");
    let rd = match std::fs::read_dir(mnt) {
        Ok(rd) => rd,
        // fallback: no /mnt folder means this machine has no Windows drives
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(Error::io("read_dir", mnt, e)),
    };
    let mut v = Vec::new();
    for e in rd {
        let e = e.map_err(|e| Error::io("read_dir", mnt, e))?;
        let n = e.file_name().to_string_lossy().into_owned();
        if n.len() == 1 && n.as_bytes()[0].is_ascii_lowercase() {
            v.push(e.path());
        }
    }
    v.sort();
    Ok(v)
}

/// Sorted subfolders; an absent or unreadable folder has none (it is searched, not required).
fn list_dirs(p: &Path) -> Vec<PathBuf> {
    // fallback: a folder that cannot be listed holds no candidates in a search
    let Ok(rd) = std::fs::read_dir(p) else { return vec![] };
    let mut v: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()).collect(); // fallback: an entry that cannot be read is not a candidate
    v.sort();
    v
}

impl Scanner for SystemScanner {
    fn du_root(&self) -> Result<(String, String)> {
        Self::du(&["-x", "--max-depth=4"], utf8(&self.du_root)?)
    }

    fn du_folders(&self, dir: &Path) -> Result<(String, String)> {
        Self::du(&["--max-depth=1"], &dir.display().to_string())
    }

    fn windows(&self, drive_root: &str, pin: Option<&str>, progress: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>> {
        use std::io::{BufRead, Read, Write};
        let py = self.python()?;
        let mut cmd = Command::new(crate::core::testrun::program(&py).map_err(Error::Other)?);
        cmd.args(["-I", "-", drive_root]);
        if let Some(p) = pin {
            cmd.args(["--pin", p]);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| Error::Other(format!("cannot run {py}: {e}")))?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let (out, last_err) = std::thread::scope(|s| {
            let w = s.spawn(move || stdin.write_all(winscan::SCRIPT.as_bytes()));
            let o = s.spawn(move || {
                let mut b = Vec::new();
                stdout.read_to_end(&mut b).map(|_| b)
            });
            let e = s.spawn(move || {
                let mut last = String::new();
                for line in std::io::BufReader::new(stderr).split(b'\n') {
                    let line = line?;
                    let line = String::from_utf8_lossy(&line).trim().to_string();
                    match line.strip_prefix("PROGRESS ").and_then(|r| r.split_whitespace().next().map(str::to_string)) {
                        Some(n) if n.bytes().all(|c| c.is_ascii_digit()) && !n.is_empty() => progress(n.parse().expect("digits")),
                        _ if !line.is_empty() => last = line,
                        _ => {}
                    }
                }
                Ok::<String, std::io::Error>(last)
            });
            (o.join(), (w.join(), e.join()))
        });
        let status = child.wait().map_err(|e| Error::Other(format!("cannot wait for {py}: {e}")))?;
        let (w, e) = last_err;
        let sent = w.map_err(|_| Error::Other("the writer of winscan.py panicked".into()))?;
        let last = e.map_err(|_| Error::Other("the reader of winscan's progress panicked".into()))?.map_err(|e| Error::Other(format!("cannot read winscan's progress: {e}")))?;
        let out = out.map_err(|_| Error::Other("the reader of winscan's output panicked".into()))?.map_err(|e| Error::Other(format!("cannot read winscan's output: {e}")))?;
        if !status.success() || out.is_empty() {
            // fallback: a process killed by a signal has no exit code
            return Err(Error::Other(format!("winscan exited {}{}", status.code().map_or("by a signal".to_string(), |c| c.to_string()), if last.is_empty() { String::new() } else { format!(": {last}") })));
        }
        // a Python that exited without reading the script is reported by how it exited, above; one that ran to the end read it all
        sent.map_err(|e| Error::Other(format!("cannot send winscan.py to {py}: {e}")))?;
        Ok(out)
    }
}

// ---------------------------------------------------------------- the state

#[derive(Default)]
struct DiskCache {
    t: f64,
    v: Option<std::result::Result<Arc<Disks>, String>>,
    busy: bool,
}

#[derive(Default)]
struct Windu {
    /// Percent done of the scans under way.
    prog: HashMap<String, u8>,
    /// Drives somebody asked to scan.
    want: BTreeSet<String>,
    /// Drive -> (when the last scan failed, why).
    fail: HashMap<String, (f64, String)>,
    cache: HashMap<String, (SystemTime, Value)>,
}

#[derive(Default)]
struct Facts {
    t: f64,
    v: Option<Vec<RootFacts>>,
    busy: bool,
    err: Option<String>,
}

/// Folder sizes by root id, then by folder name.
pub type SizeMap = HashMap<String, HashMap<String, u64>>;

#[derive(Default)]
struct Sizes {
    t: f64,
    v: SizeMap,
    /// Root id -> why its folders could not be measured at the last scan (its earlier sizes stay).
    errs: HashMap<String, String>,
    busy: bool,
    err: Option<String>,
}

pub struct Storage {
    cfg: Config,
    state: State,
    home: PathBuf,
    scanner: Box<dyn Scanner>,
    /// A test run that did not ask for `disks` (`core::testrun`): no loop starts, so a test server never scans the real disks.
    scans_off: bool,
    /// The time of scans and failures; tests set their own.
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    /// One folder-size scan at a time, WSL or Windows.
    scan_lock: Mutex<()>,
    disks: Mutex<DiskCache>,
    du: Mutex<Option<(SystemTime, Value)>>,
    windu: Mutex<Windu>,
    wake: (Mutex<bool>, Condvar),
    facts: Mutex<Facts>,
    sizes: Mutex<Sizes>,
}

fn mtime_of(p: &Path) -> Result<Option<SystemTime>> {
    match std::fs::metadata(p) {
        Ok(m) => Ok(Some(m.modified().map_err(|e| Error::io("stat", p, e))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("stat", p, e)),
    }
}

/// A JSON file of the state folder, read again only when its time changes. Absent: None. Unreadable or not JSON: an error naming the file.
fn read_json_cached(p: &Path, cache: &mut Option<(SystemTime, Value)>) -> Result<Option<Value>> {
    let Some(mt) = mtime_of(p)? else { return Ok(None) };
    if cache.as_ref().is_none_or(|(t, _)| *t != mt) {
        let text = std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| Error::Other(format!("{} is not JSON: {e}", p.display())))?;
        *cache = Some((mt, v));
    }
    Ok(cache.as_ref().map(|(_, v)| v.clone()))
}

/// A scan writes the state folder, so in shadow mode it is refused before it runs anything.
fn refuse_in_shadow(op: &'static str, path: &Path) -> Result<()> {
    if is_shadow() {
        return Err(Error::Shadow { op, path: path.to_path_buf() });
    }
    Ok(())
}

/// `du --null` output as (path, bytes). A piece that is not `size<TAB>path` is an error.
pub fn parse_du(text: &str) -> Result<Vec<(String, u64)>> {
    let mut out = Vec::new();
    for piece in text.split('\0').filter(|p| !p.is_empty()) {
        let (size, path) = piece.split_once('\t').ok_or_else(|| Error::Other(format!("du printed {piece:?}, not `size<TAB>path`")))?;
        let size: u64 = size.trim().parse().map_err(|e| Error::Other(format!("du printed the size {size:?}: {e}")))?;
        out.push((path.to_string(), size));
    }
    Ok(out)
}

fn first_line(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("no message") // fallback: the text of an empty message
}

/// `/mnt/<letter>/...` as a Windows path with backslashes; None for any other path.
pub fn to_win_path(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    let rest = s.strip_prefix("/mnt/")?;
    let mut cs = rest.chars();
    let letter = cs.next().filter(|c| c.is_ascii_lowercase())?;
    let tail = cs.as_str();
    if !(tail.is_empty() || tail.starts_with('/')) {
        return None;
    }
    Some(format!("{}:{}", letter.to_ascii_uppercase(), if tail.is_empty() { "\\".to_string() } else { tail.replace('/', "\\") }))
}

impl Storage {
    pub fn new(cfg: Config, state: State, home: PathBuf, scanner: Box<dyn Scanner>) -> Self {
        Storage {
            cfg,
            state,
            home,
            scanner,
            scans_off: false,
            clock: Box::new(when::now),
            scan_lock: Mutex::new(()),
            disks: Mutex::new(DiskCache::default()),
            du: Mutex::new(None),
            windu: Mutex::new(Windu::default()),
            wake: (Mutex::new(false), Condvar::new()),
            facts: Mutex::new(Facts::default()),
            sizes: Mutex::new(Sizes::default()),
        }
    }

    /// The real one for this machine's config.
    pub fn system(ctx: &Ctx) -> Storage {
        let mut s = Storage::new(ctx.cfg.clone(), ctx.state.clone(), ctx.home.clone(), Box::new(SystemScanner::new(&ctx.cfg)));
        s.scans_off = !testrun::allowed(Outside::Disks);
        s
    }

    /// The same, with its own clock (tests).
    #[cfg(test)]
    fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn du_file(&self) -> PathBuf {
        self.state.dir().join("du.json")
    }

    fn windu_file(&self, drive: &str) -> PathBuf {
        self.state.dir().join(format!("windu-{}.json", drive[..1].to_uppercase()))
    }

    // ------------------------------------------------------------ disks

    /// Windows drives, the WSL file system and its disk image, refreshed every [`DISK_EVERY_S`]: the first reading is taken on the
    /// calling thread; later ones on their own thread while the last value is returned. A failed reading is returned (loudly) until a
    /// later one works.
    pub fn disks(self: &Arc<Self>) -> Result<Arc<Disks>> {
        let now = when::now();
        let mut g = self.disks.lock().expect("disks lock");
        if g.v.is_none() {
            drop(g);
            let d = Arc::new(read_disks(&self.cfg)?);
            let mut g = self.disks.lock().expect("disks lock");
            g.t = when::now();
            g.v = Some(Ok(Arc::clone(&d)));
            return Ok(d);
        }
        if now - g.t >= DISK_EVERY_S && !g.busy {
            g.busy = true;
            let me = Arc::clone(self);
            let spawned = std::thread::Builder::new().name("disks".into()).spawn(move || me.refresh_disks());
            if let Err(e) = spawned {
                g.busy = false;
                return Err(Error::Other(format!("cannot start a thread to read the disks: {e}")));
            }
        }
        match g.v.as_ref().expect("checked above") {
            Ok(d) => Ok(Arc::clone(d)),
            Err(e) => Err(Error::Other(e.clone())),
        }
    }

    fn refresh_disks(&self) {
        let r = read_disks(&self.cfg);
        let mut g = self.disks.lock().expect("disks lock");
        match r {
            Ok(d) => {
                g.t = when::now();
                g.v = Some(Ok(Arc::new(d)));
            }
            Err(e) => {
                eprintln!("job serve: disks: {e}");
                g.t = when::now() - DISK_EVERY_S + DISK_RETRY_S;
                g.v = Some(Err(format!("disks: {e}")));
            }
        }
        g.busy = false;
    }

    /// `machine.disks`: volumes, the WSL disk, the `du` breakdown and the state of the Windows scans.
    pub fn disks_block(&self, d: &Disks) -> Result<Value> {
        let mut wsl = Map::new();
        wsl.insert("used".into(), json!(d.wsl.used));
        wsl.insert("total".into(), json!(d.wsl.total));
        wsl.insert("free".into(), json!(d.wsl.free));
        wsl.insert("image".into(), json!(d.wsl.image));
        wsl.insert("image_drive".into(), json!(d.wsl.image_drive));
        if let Some(p) = &d.wsl.image_path {
            wsl.insert("image_path".into(), json!(p.display().to_string()));
        }
        let mut block = json!({
            "volumes": d.volumes.iter().map(|v| json!({"name": v.name, "total": v.total, "free": v.free})).collect::<Vec<_>>(),
            "wsl": wsl,
            "breakdown": null,
            "scans": self.windu_status()?,
            "floor": self.cfg.disk_floor.bytes(),
            "warn": self.cfg.disk_warn.bytes(),
        });
        // what could not be read is named, as Python has no such keys they appear only when there is something to say
        if !d.unreadable.is_empty() {
            block["unreadable"] = json!(d.unreadable.iter().map(|(n, e)| json!({"name": n, "error": e})).collect::<Vec<_>>());
        }
        if !d.image_problems.is_empty() {
            block["image_problems"] = json!(d.image_problems.iter().map(|(p, e)| json!({"path": p, "error": e})).collect::<Vec<_>>());
        }
        // A damaged `du.json` shows no breakdown and says why in `breakdown_error` (job.py `du_info` read bad JSON as None, silently);
        // the rest of the sample still stands.
        match self.du_info() {
            Ok(v) => block["breakdown"] = v.unwrap_or(Value::Null), // fallback: no scan yet means no breakdown, as Python
            Err(e) => {
                fallback::used_once(&self.du_file().display().to_string(), "du.json", &e, "no breakdown shown, the cause in breakdown_error");
                block["breakdown_error"] = json!(e.to_string());
            }
        }
        Ok(block)
    }

    /// The raised low-disk notices (`run::diskwarn`): each disk's crossing is recorded in the state folder, once.
    pub fn disk_warnings(&self, d: &Disks, now: f64) -> Result<Vec<diskwarn::Raised>> {
        diskwarn::check(&self.cfg, d, now)
    }

    // ------------------------------------------------------------ du

    /// The saved `du` scan {t, took, entries, unreadable}, None before the first.
    pub fn du_info(&self) -> Result<Option<Value>> {
        let mut c = self.du.lock().expect("du lock");
        read_json_cached(&self.du_file(), &mut c)
    }

    /// Folder sizes on the WSL file system: `du -x`, 4 levels deep, at idle priority (about 1.5 min). Saved as `du.json`.
    pub fn du_scan(&self) -> Result<Value> {
        refuse_in_shadow("scan", &self.du_file())?;
        let _g = self.scan_lock.lock().expect("scan lock");
        // one at a time across processes too (the server's loop and `job du` share the state folder); released when `lock` closes
        let path = self.state.dir().join("du.lock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| Error::io("open", &path, e))?;
        flock(&lock, FlockOperation::LockExclusive).map_err(|e| Error::io("flock", &path, e.into()))?;
        let root = utf8(&self.cfg.du_root)?;
        let t0 = self.now();
        let (out, err) = self.scanner.du_root()?;
        let all = from_root(parse_du(&out)?, root)?;
        if !all.iter().any(|(p, _)| p == "/") {
            return Err(Error::Other(format!("du printed no total for {root}: {}", first_line(&err))));
        }
        let entries: Vec<Value> = all.into_iter().filter(|(p, s)| *s >= DU_FLOOR || p == "/").map(|(p, s)| json!([p, s])).collect();
        let t = self.now();
        let v = json!({"t": t, "took": (t - t0).round_ties_even() as u64, "entries": entries,
                       "unreadable": err.lines().filter(|l| l.contains("Permission denied")).count()});
        write_atomic(&self.du_file(), serde_json::to_string(&v).expect("JSON serialises").as_bytes(), Mode::Default)?;
        Ok(v)
    }

    /// One look of the `du` loop: scan if there is no scan or it is over [`DU_MAX_AGE_S`] old. True if it scanned.
    pub fn du_pass(&self, now: f64) -> Result<bool> {
        let due = match self.du_info() {
            Ok(Some(v)) => now - v["t"].as_f64().ok_or_else(|| Error::Other(format!("{} has no time `t`", self.du_file().display())))? > DU_MAX_AGE_S,
            Ok(None) => true,
            Err(e) => {
                fallback::used("du.json", e, "a new du scan");
                true
            }
        };
        if due {
            self.du_scan()?;
        }
        Ok(due)
    }

    // ------------------------------------------------------------ Windows drives

    /// The saved scan of a drive (`C:`), None before the first.
    fn windu_load(&self, drive: &str) -> Result<Option<Value>> {
        let mut w = self.windu.lock().expect("windu lock");
        let f = self.windu_file(drive);
        let mut slot = w.cache.remove(drive);
        let r = read_json_cached(&f, &mut slot);
        if let Some(s) = slot {
            w.cache.insert(drive.to_string(), s);
        }
        r
    }

    /// Per drive: when it was measured, how long that took, the percentage while a scan runs, the last failure.
    pub fn windu_status(&self) -> Result<Value> {
        let mut out: Map<String, Value> = Map::new();
        let dir = self.state.dir();
        let rd = std::fs::read_dir(dir).map_err(|e| Error::io("read_dir", dir, e))?;
        let mut letters = Vec::new();
        let mut misnamed: Vec<(String, String)> = Vec::new();
        for e in rd {
            let name = e.map_err(|e| Error::io("read_dir", dir, e))?.file_name().to_string_lossy().into_owned();
            if let Some(l) = name.strip_prefix("windu-").and_then(|r| r.strip_suffix(".json")).filter(|l| l.chars().count() == 1) {
                if l.chars().all(|c| c.is_ascii_uppercase()) {
                    letters.push(format!("{l}:"));
                } else {
                    // the loader reads windu-<UPPERCASE>.json only: say so, do not read another name
                    misnamed.push((format!("{}:", l.to_uppercase()), name));
                }
            }
        }
        letters.sort();
        for (d, name) in misnamed {
            if !letters.contains(&d) {
                let e = format!("{} is misnamed: the drive letter must be uppercase ({})", dir.join(&name).display(), self.windu_file(&d).file_name().expect("a name").to_string_lossy());
                fallback::used_once(&name, "windu scan file", &e, "that drive shown with its error");
                out.insert(d, json!({"error": e}));
            }
        }
        for d in letters {
            // One damaged scan file shows that drive with its cause in `error` and leaves the other drives and the sample up (job.py
            // `windu_load` read bad JSON as None and left the drive out, silently).
            let one = (|| -> Result<Value> {
                let v = self.windu_load(&d)?.ok_or_else(|| Error::Other(format!("{} vanished while it was read", self.windu_file(&d).display())))?;
                let t = v.get("t").filter(|t| t.is_number()).cloned().ok_or_else(|| Error::Other(format!("{} has no time `t`", self.windu_file(&d).display())))?;
                // fallback: a scan file written by an older version lacks these figures; the page shows them as null
                let get = |k: &str| v.get(k).cloned().unwrap_or(Value::Null);
                Ok(json!({"t": t, "took": get("took"), "cpu": get("cpu"), "unreadable": get("unreadable")}))
            })();
            out.insert(
                d.clone(),
                match one {
                    Ok(v) => v,
                    Err(e) => {
                        fallback::used_once(&self.windu_file(&d).display().to_string(), "windu scan file", &e, "that drive shown with its error");
                        json!({"error": e.to_string()})
                    }
                },
            );
        }
        let w = self.windu.lock().expect("windu lock");
        for (d, pct) in &w.prog {
            out.entry(d.clone()).or_insert_with(|| json!({})).as_object_mut().expect("an object").insert("pct".into(), json!(pct));
        }
        for d in &w.want {
            out.entry(d.clone()).or_insert_with(|| json!({})).as_object_mut().expect("an object").entry("pct").or_insert(json!(0));
        }
        for (d, (_, why)) in &w.fail {
            out.entry(d.clone()).or_insert_with(|| json!({})).as_object_mut().expect("an object").insert("error".into(), json!(why));
        }
        Ok(Value::Object(out))
    }

    /// Measure one drive with winscan.py (idle CPU and background I/O priority, one thread) and save it. `used` (bytes in use) turns
    /// the progress into a percentage; `image_path` (the WSL disk image) is kept in the tree when it lies on this drive.
    pub fn win_scan(&self, drive: &str, used: Option<u64>, image_path: Option<&Path>) -> Result<Value> {
        refuse_in_shadow("scan", &self.windu_file(drive))?;
        let _g = self.scan_lock.lock().expect("scan lock");
        self.windu.lock().expect("windu lock").prog.insert(drive.to_string(), 0);
        let r = self.win_scan_inner(drive, used, image_path);
        let mut w = self.windu.lock().expect("windu lock");
        match &r {
            Ok(_) => {
                w.fail.remove(drive);
            }
            Err(e) => {
                w.fail.insert(drive.to_string(), (self.now(), e.to_string().chars().take(200).collect()));
            }
        }
        w.prog.remove(drive);
        w.want.remove(drive);
        r
    }

    fn win_scan_inner(&self, drive: &str, used: Option<u64>, image_path: Option<&Path>) -> Result<Value> {
        let pin = image_path.and_then(to_win_path).filter(|p| p.to_uppercase().starts_with(&drive.to_uppercase()));
        let progress = |bytes: u64| {
            if let Some(u) = used.filter(|u| *u > 0) {
                let pct = (100.0 * bytes as f64 / u as f64).round_ties_even().min(99.0) as u8;
                self.windu.lock().expect("windu lock").prog.insert(drive.to_string(), pct);
            }
        };
        let bytes = self.scanner.windows(&format!("{drive}\\"), pin.as_deref(), &progress)?;
        let mut v: Value = serde_json::from_slice(&bytes).map_err(|e| Error::Other(format!("winscan printed text that is not JSON: {e}")))?;
        let obj = v.as_object_mut().ok_or_else(|| Error::Other("winscan printed JSON that is not an object".into()))?;
        if !obj.get("tree").is_some_and(Value::is_object) {
            return Err(Error::Other("winscan printed no `tree`".into()));
        }
        obj.insert("t".into(), json!(self.now()));
        write_atomic(&self.windu_file(drive), serde_json::to_string(&v).expect("JSON serialises").as_bytes(), Mode::Default)?;
        Ok(v)
    }

    /// Ask for a scan of these drives (all of them when None) and wake the loop.
    pub fn request_windu(self: &Arc<Self>, drives: Option<Vec<String>>) -> Result<()> {
        refuse_in_shadow("request a scan for", &self.state.dir().join("windu-*.json"))?;
        let names = match drives {
            Some(d) => d,
            None => self.disks()?.volumes.iter().map(|v| v.name.clone()).collect(),
        };
        self.windu.lock().expect("windu lock").want.extend(names);
        *self.wake.0.lock().expect("wake lock") = true;
        self.wake.1.notify_all();
        Ok(())
    }

    /// One look of the Windows loop: scan each drive that was asked for, or has no scan, or whose scan is over [`WINDU_MAX_AGE_S`] old
    /// (unless one failed less than [`WINDU_RETRY_S`] ago). Returns the drives it scanned; a scan that fails is logged and recorded
    /// (the page shows it) and does not stop the others.
    pub fn windu_pass(self: &Arc<Self>, now: f64) -> Result<Vec<String>> {
        let di = self.disks()?;
        let mut done = Vec::new();
        for vol in &di.volumes {
            let d = &vol.name;
            let v = match self.windu_load(d) {
                Ok(v) => v,
                Err(e) => {
                    fallback::used("windu scan file", e, "a new scan of the drive");
                    None
                }
            };
            let (wanted, failed_at) = {
                let w = self.windu.lock().expect("windu lock");
                (w.want.contains(d), w.fail.get(d).map(|f| f.0))
            };
            let t = v.as_ref().and_then(|v| v["t"].as_f64());
            let recent_fail = failed_at.is_some_and(|f| now - f < WINDU_RETRY_S);
            let stale = t.is_none_or(|t| now - t > WINDU_MAX_AGE_S);
            if wanted || (!recent_fail && stale) {
                match self.win_scan(d, Some(vol.total.saturating_sub(vol.free)), di.wsl.image_path.as_deref()) {
                    Ok(_) => done.push(d.clone()),
                    Err(e) => eprintln!("job serve: windu {d}: {e}"),
                }
            }
        }
        Ok(done)
    }

    /// What the page shows for a drive: its saved scan, system folders marked, the Linux tree grafted into the WSL disk image.
    pub fn disk_tree(self: &Arc<Self>, drive: &str) -> Result<Option<Value>> {
        let Some(mut v) = self.windu_load(drive)? else { return Ok(None) };
        let tree = v.get_mut("tree").ok_or_else(|| Error::Other(format!("{} has no `tree`", self.windu_file(drive).display())))?;
        winscan::mark_system(tree);
        let d = self.disks()?;
        if let (Some(img), Some(dd)) = (&d.wsl.image_path, &d.wsl.image_drive) {
            if dd == drive {
                let bd = self.du_info()?;
                let linux = match &bd {
                    Some(b) => {
                        let mut entries = Vec::new();
                        for e in b["entries"].as_array().ok_or_else(|| Error::Other("du.json has no `entries`".into()))? {
                            let p = e[0].as_str().ok_or_else(|| Error::Other("du.json: an entry has no path".into()))?;
                            let s = e[1].as_u64().ok_or_else(|| Error::Other("du.json: an entry has no size".into()))?;
                            entries.push((p.to_string(), s));
                        }
                        winscan::du_to_tree(&entries, DU_FLOOR)
                    }
                    None => None,
                };
                let name = img.file_name().ok_or_else(|| Error::Other(format!("the WSL image path {} has no file name", img.display())))?.to_string_lossy().into_owned();
                if winscan::graft_wsl(tree, &name, linux.as_ref()) {
                    if let Some(b) = bd {
                        v["wsl_t"] = b["t"].clone();
                    }
                }
            }
        }
        Ok(Some(v))
    }

    /// Start the loops that keep the scans fresh. Not in shadow mode (those write the state folder) and not in a test run.
    /// A server on port 0 (`ephemeral`) is a test server: it scans no Windows drive, and of the disk only a `du_root` it was given.
    pub fn start_loops(self: &Arc<Self>, ephemeral: bool) -> Result<()> {
        if is_shadow() || self.scans_off {
            return Ok(());
        }
        if ephemeral {
            eprintln!("job serve: port 0 is a test server: no Windows drive scan, and a disk scan only of a `du_root` other than /");
        }
        if !ephemeral || self.cfg.du_root != Path::new("/") {
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("du".into())
                .spawn(move || loop {
                    if let Err(e) = me.du_pass(when::now()) {
                        eprintln!("job serve: du: {e}");
                    }
                    std::thread::sleep(Duration::from_secs_f64(LOOP_S));
                })
                .map_err(|e| Error::Other(format!("cannot start the du thread: {e}")))?;
        }
        if ephemeral {
            return Ok(());
        }
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("windu".into())
            .spawn(move || loop {
                if let Err(e) = me.windu_pass(when::now()) {
                    eprintln!("job serve: windu: {e}");
                }
                let g = me.wake.0.lock().expect("wake lock");
                let (mut g, _) = me.wake.1.wait_timeout_while(g, Duration::from_secs_f64(LOOP_S), |w| !*w).expect("wake lock");
                *g = false;
            })
            .map_err(|e| Error::Other(format!("cannot start the windu thread: {e}")))?;
        Ok(())
    }

    // ------------------------------------------------------------ workspaces

    /// The roots the view lists: every project root, the Windows code folder if configured, the shared builds folder.
    pub fn root_specs(&self) -> Vec<RootSpec> {
        let tilde = |p: &Path| match p.strip_prefix(&self.home) {
            Ok(r) if r.as_os_str().is_empty() => "~".to_string(),
            Ok(r) => format!("~/{}", r.display()),
            // fallback: a path outside the home folder is shown in full
            Err(_) => p.display().to_string(),
        };
        let mut v: Vec<RootSpec> = self
            .cfg
            .project_roots
            .iter()
            .enumerate()
            .map(|(i, p)| RootSpec { id: if i == 0 { "wsl-code".into() } else { format!("code-{i}") }, name: format!("WSL {}", tilde(p)), path: p.clone() })
            .collect();
        if let Some(w) = &self.cfg.win_code {
            v.push(RootSpec { id: "win-code".into(), name: "Windows Code".into(), path: w.clone() });
        }
        v.push(RootSpec { id: "opt".into(), name: format!("Shared builds {}", tilde(&self.cfg.opt_root)), path: self.cfg.opt_root.clone() });
        v
    }

    /// Read the folders of every root again (stat and a few small files).
    pub fn refresh_facts(&self) -> Result<()> {
        let r = workspaces::scan_facts(&self.root_specs());
        let mut g = self.facts.lock().expect("facts lock");
        g.busy = false;
        match r {
            Ok(v) => {
                g.t = when::now();
                g.v = Some(v);
                g.err = None;
                Ok(())
            }
            Err(e) => {
                g.t = when::now() - WS_TTL_S + SCAN_RETRY_S;
                g.err = Some(format!("workspaces scan: {e}"));
                Err(e)
            }
        }
    }

    /// Folder sizes of every root that exists, and the roots whose `du` failed (their earlier sizes stay in the first map).
    fn measure_sizes(&self) -> Result<(SizeMap, HashMap<String, String>)> {
        let _g = self.scan_lock.lock().expect("scan lock");
        let mut out = self.sizes.lock().expect("sizes lock").v.clone();
        let mut errs = HashMap::new();
        for s in self.root_specs().iter().filter(|s| s.path.is_dir()) {
            match self.measure_root(&s.path) {
                Ok(sizes) => {
                    out.insert(s.id.clone(), sizes);
                }
                Err(e) => {
                    fallback::used_once(&format!("{}\0{e}", s.path.display()), "folder sizes", &e, "that root keeps its earlier sizes and shows the cause");
                    errs.insert(s.id.clone(), format!("folder sizes: {e}"));
                }
            }
        }
        Ok((out, errs))
    }

    /// `du --max-depth=1` of one root: size by folder name.
    fn measure_root(&self, path: &Path) -> Result<HashMap<String, u64>> {
        let (text, err) = self.scanner.du_folders(path)?;
        let rows = parse_du(&text)?;
        if rows.is_empty() {
            return Err(Error::Other(format!("du of {} printed nothing: {}", path.display(), first_line(&err))));
        }
        Ok(rows.into_iter().map(|(p, n)| (p.trim_end_matches('/').rsplit('/').next().expect("rsplit yields one piece").to_string(), n)).collect())
    }

    /// Measure the folders of every root that exists: `du --max-depth=1` at idle priority (a minute or so). One root whose `du` fails
    /// keeps its earlier sizes and shows its cause; the other roots are measured and served (job.py `_workspaces_sizes` measured each
    /// root on its own).
    pub fn refresh_sizes(&self) -> Result<()> {
        let r = self.measure_sizes();
        let mut g = self.sizes.lock().expect("sizes lock");
        g.busy = false;
        match r {
            Ok((v, errs)) => {
                g.t = when::now();
                if !errs.is_empty() {
                    g.t = when::now() - SIZES_TTL_S + SCAN_RETRY_S; // the failed root is tried again soon, the others stay
                }
                g.v = v;
                g.errs = errs;
                g.err = None;
                Ok(())
            }
            Err(e) => {
                g.t = when::now() - SIZES_TTL_S + SCAN_RETRY_S;
                g.err = Some(format!("folder sizes: {e}"));
                Err(e)
            }
        }
    }

    /// `/api/workspaces`: the cached scans joined (empty roots until the first scan ends). A stale scan starts again on its own thread.
    pub fn workspaces(self: &Arc<Self>) -> Result<Value> {
        self.kick_scans()?;
        self.workspaces_now()
    }

    /// The folder sizes the size scan holds (root id -> folder name -> bytes) and when it ended; a stale scan starts again on its own thread.
    /// The CLAUDE.md map reads them (job.py `code_sizes`).
    pub fn sizes_now(self: &Arc<Self>) -> Result<(SizeMap, Option<f64>)> {
        self.kick_scans()?;
        let s = self.sizes.lock().expect("sizes lock");
        Ok((s.v.clone(), (s.t != 0.0).then_some(s.t)))
    }

    /// Starts the folder-facts scan and the folder-size scan when theirs are stale and none runs (each on its own thread).
    fn kick_scans(self: &Arc<Self>) -> Result<()> {
        let now = when::now();
        let start_facts = {
            let mut g = self.facts.lock().expect("facts lock");
            let go = now - g.t >= WS_TTL_S && !g.busy;
            g.busy |= go;
            go
        };
        let start_sizes = {
            let mut g = self.sizes.lock().expect("sizes lock");
            // a preview runs no `du` over the project roots: the sizes are served as "preview: not run"
            let go = !is_shadow() && now - g.t >= SIZES_TTL_S && !g.busy;
            g.busy |= go;
            go
        };
        // the two scans are independent, as in Python: the folder facts take milliseconds, the sizes about a minute
        if start_sizes {
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("sizes".into())
                .spawn(move || {
                    if let Err(e) = me.refresh_sizes() {
                        eprintln!("job serve: {e}");
                    }
                })
                .map_err(|e| {
                    self.sizes.lock().expect("sizes lock").busy = false; // so the next request can try again
                    Error::Other(format!("cannot start the sizes thread: {e}"))
                })?;
        }
        if start_facts {
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("facts".into())
                .spawn(move || {
                    if let Err(e) = me.refresh_facts() {
                        eprintln!("job serve: {e}");
                    }
                })
                .map_err(|e| {
                    self.facts.lock().expect("facts lock").busy = false; // so the next request can try again
                    Error::Other(format!("cannot start the workspaces thread: {e}"))
                })?;
        }
        Ok(())
    }

    /// The view from what the scans hold now.
    pub fn workspaces_now(&self) -> Result<Value> {
        let f = self.facts.lock().expect("facts lock");
        let s = self.sizes.lock().expect("sizes lock");
        if let Some(e) = f.err.as_ref().or(s.err.as_ref()) {
            return Err(Error::Other(e.clone()));
        }
        let placeholder: Vec<RootFacts> = match &f.v {
            Some(_) => vec![],
            None => self.root_specs().into_iter().map(|r| RootFacts { key: r.id.clone(), id: r.id, name: r.name, path: r.path, facts: vec![], error: None }).collect(),
        };
        let roots = workspaces::build(f.v.as_deref().unwrap_or(&placeholder), &s.v, &s.errs); // fallback: before the first scan the roots are listed with no folders
        let t = f.v.as_ref().map(|_| f.t);
        let sized = (s.t != 0.0).then_some(s.t);
        let mut out = json!({"t": t, "sized_t": sized, "roots": roots});
        if is_shadow() {
            out["sizes"] = json!("preview: not run");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use crate::run::preflight::{Volume, Wsl};
    use std::sync::atomic::{AtomicU64, Ordering};

    const GIB: u64 = 1 << 30;

    /// Answers from text; counts what it was asked.
    struct Fake {
        du_root: Mutex<Result<(String, String)>>,
        folders: HashMap<String, String>,
        win: Mutex<Result<String>>,
        calls: AtomicU64,
        pins: Mutex<Vec<Option<String>>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { du_root: Mutex::new(Ok((String::new(), String::new()))), folders: HashMap::new(), win: Mutex::new(Err(Error::Other("no python".into()))), calls: AtomicU64::new(0), pins: Mutex::new(vec![]) }
        }
    }

    impl Scanner for Arc<Fake> {
        fn du_root(&self) -> Result<(String, String)> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &*self.du_root.lock().unwrap() {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(Error::Other(e.to_string())),
            }
        }
        fn du_folders(&self, dir: &Path) -> Result<(String, String)> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok((self.folders.get(dir.to_str().unwrap()).cloned().unwrap_or_default(), String::new()))
        }
        fn windows(&self, root: &str, pin: Option<&str>, progress: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.pins.lock().unwrap().push(pin.map(String::from));
            progress(50);
            assert!(root.ends_with(":\\"), "{root}");
            match &*self.win.lock().unwrap() {
                Ok(t) => Ok(t.clone().into_bytes()),
                Err(e) => Err(Error::Other(e.to_string())),
            }
        }
    }

    fn storage(name: &str, fake: &Arc<Fake>) -> (Arc<Storage>, PathBuf) {
        let d = scratch(name);
        std::fs::create_dir_all(d.join("state")).unwrap();
        let mut cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        cfg.project_roots = vec![d.join("Code")];
        cfg.opt_root = d.join("opt");
        cfg.win_code = Some(d.join("wincode"));
        let st = State::new(d.join("state"));
        (Arc::new(Storage::new(cfg, st, d.clone(), Box::new(Arc::clone(fake)))), d)
    }

    fn du_text(rows: &[(&str, u64)]) -> String {
        rows.iter().map(|(p, s)| format!("{s}\t{p}\0")).collect()
    }

    #[test]
    fn du_output_is_parsed_and_a_bad_piece_is_an_error() {
        assert_eq!(parse_du(&format!("10\t/a b\0{}\t/\0", 300)).unwrap(), [("/a b".to_string(), 10), ("/".to_string(), 300)]);
        assert!(parse_du("ten\t/a\0").is_err());
        assert!(parse_du("10 /a\0").is_err());
    }

    #[test]
    fn a_du_scan_keeps_big_folders_counts_unreadable_ones_and_is_saved() {
        let fake = Arc::new(Fake::new());
        *fake.du_root.lock().unwrap() = Ok((
            du_text(&[("/home/u", 900 * (1 << 20)), ("/tmp", 1000), ("/", 2 * GIB), ("/var", 256 << 20)]),
            "du: cannot read directory '/root': Permission denied\ndu: cannot read directory '/x': Permission denied\n".into(),
        ));
        let (s, _) = storage("du-scan", &fake);
        assert_eq!(s.du_info().unwrap(), None);
        let v = s.du_scan().unwrap();
        // 256 MiB or more stays (the floor is inclusive), `/` stays, /tmp (1000 bytes) goes
        assert_eq!(v["entries"], json!([["/home/u", 900u64 << 20], ["/", 2 * GIB], ["/var", 256u64 << 20]]));
        assert_eq!(v["unreadable"], 2);
        assert_eq!(s.du_info().unwrap().unwrap(), v);
        assert!(!s.du_pass(v["t"].as_f64().unwrap() + 3600.0).unwrap()); // fresh: no new scan
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert!(s.du_pass(v["t"].as_f64().unwrap() + DU_MAX_AGE_S + 1.0).unwrap());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_du_scan_waits_while_another_process_scans_into_the_same_state_folder() {
        let fake = Arc::new(Fake::new());
        *fake.du_root.lock().unwrap() = Ok((du_text(&[("/", GIB)]), String::new()));
        let (s, _) = storage("du-one-at-a-time", &fake);
        let other = std::fs::File::create(s.state.dir().join("du.lock")).unwrap();
        rustix::fs::flock(&other, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let s2 = Arc::clone(&s);
        let t = std::thread::spawn(move || s2.du_scan().map(|_| ()));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "a second du ran while the first held the lock");
        drop(other);
        t.join().unwrap().unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_du_scan_without_a_total_fails_and_writes_nothing() {
        let fake = Arc::new(Fake::new());
        *fake.du_root.lock().unwrap() = Ok((String::new(), "du: not found\n".into()));
        let (s, _) = storage("du-fail", &fake);
        assert_eq!(s.du_scan().unwrap_err().to_string(), "du printed no total for /: du: not found");
        assert_eq!(s.du_info().unwrap(), None);
        *fake.du_root.lock().unwrap() = Err(Error::Other("cannot run nice".into()));
        assert_eq!(s.du_scan().unwrap_err().to_string(), "cannot run nice");
    }

    #[test]
    fn a_damaged_du_file_is_an_error_naming_it_and_the_loop_scans_again() {
        let fake = Arc::new(Fake::new());
        *fake.du_root.lock().unwrap() = Ok((du_text(&[("/", GIB)]), String::new()));
        let (s, d) = storage("du-bad", &fake);
        std::fs::write(d.join("state/du.json"), "{not json").unwrap();
        assert!(s.du_info().unwrap_err().to_string().contains("du.json is not JSON"));
        let before = fallback::count();
        assert!(s.du_pass(1.0).unwrap());
        assert!(fallback::count() > before); // the substitute is counted (the counter is global: other tests in the process add to it)
        assert_eq!(s.du_info().unwrap().unwrap()["entries"], json!([["/", GIB]]));
    }

    fn win_json() -> String {
        json!({"tree": {"n": "C:", "s": 900, "c": [{"n": "Windows", "s": 300}, {"n": "ext4.vhdx", "s": 400, "f": true}]}, "files": 5, "unreadable": 2, "hardlinked": 0, "took": 1.5, "cpu": 0.5}).to_string()
    }

    #[test]
    fn a_windows_scan_is_saved_with_its_time_and_shown_in_the_status() {
        let fake = Arc::new(Fake::new());
        *fake.win.lock().unwrap() = Ok(win_json());
        let (s, d) = storage("win-ok", &fake);
        let image = PathBuf::from("/mnt/c/Users/u/AppData/Local/wsl/x/ext4.vhdx");
        let v = s.win_scan("C:", Some(1000), Some(&image)).unwrap();
        assert!(v["t"].as_f64().unwrap() > 1.0e9);
        assert!(d.join("state/windu-C.json").is_file());
        assert_eq!(fake.pins.lock().unwrap()[0].as_deref(), Some("C:\\Users\\u\\AppData\\Local\\wsl\\x\\ext4.vhdx"));
        let st = s.windu_status().unwrap();
        assert_eq!(st["C:"], json!({"t": v["t"], "took": 1.5, "cpu": 0.5, "unreadable": 2}));
        // an image on another drive is not pinned
        s.win_scan("D:", None, Some(&image)).unwrap();
        assert_eq!(fake.pins.lock().unwrap()[1], None);
    }

    #[test]
    fn a_failed_windows_scan_is_recorded_for_the_page_and_returned() {
        let fake = Arc::new(Fake::new());
        let (s, d) = storage("win-fail", &fake);
        let e = s.win_scan("C:", Some(10), None).unwrap_err();
        assert_eq!(e.to_string(), "no python");
        assert_eq!(s.windu_status().unwrap(), json!({"C:": {"error": "no python"}}));
        assert!(!d.join("state/windu-C.json").exists());
        *fake.win.lock().unwrap() = Ok("not json".into());
        assert!(s.win_scan("C:", Some(10), None).unwrap_err().to_string().contains("not JSON"));
        *fake.win.lock().unwrap() = Ok(json!({"files": 1}).to_string());
        assert_eq!(s.win_scan("C:", Some(10), None).unwrap_err().to_string(), "winscan printed no `tree`");
    }

    /// A scanner that reads the status while it runs, as the page would.
    struct Peek {
        store: Arc<Mutex<Option<Arc<Storage>>>>,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    impl Peek {
        fn look(&self) {
            let v = self.store.lock().unwrap().as_ref().unwrap().windu_status().unwrap();
            self.seen.lock().unwrap().push(v);
        }
    }

    impl Scanner for Peek {
        fn du_root(&self) -> Result<(String, String)> {
            unreachable!()
        }
        fn du_folders(&self, _: &Path) -> Result<(String, String)> {
            unreachable!()
        }
        fn windows(&self, _: &str, _: Option<&str>, progress: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>> {
            progress(50);
            self.look();
            progress(1000); // more than the bytes in use: shown as 99, never 100
            self.look();
            Ok(win_json().into_bytes())
        }
    }

    #[test]
    fn progress_shows_as_a_percentage_and_a_request_shows_zero() {
        let d = scratch("win-pct");
        std::fs::create_dir_all(d.join("state")).unwrap();
        let cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        let (store, seen) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(vec![])));
        let s = Arc::new(Storage::new(cfg, State::new(d.join("state")), d, Box::new(Peek { store: Arc::clone(&store), seen: Arc::clone(&seen) })));
        *store.lock().unwrap() = Some(Arc::clone(&s));
        s.windu.lock().unwrap().want.insert("C:".into());
        assert_eq!(s.windu_status().unwrap(), json!({"C:": {"pct": 0}})); // asked for, not started
        s.win_scan("C:", Some(100), None).unwrap(); // 100 bytes in use
        assert_eq!(*seen.lock().unwrap(), [json!({"C:": {"pct": 50}}), json!({"C:": {"pct": 99}})]);
        assert_eq!(s.windu_status().unwrap()["C:"].get("pct"), None); // done: the request and the percentage are gone
    }

    fn disks(drive_free: u64) -> Arc<Disks> {
        Arc::new(Disks {
            volumes: vec![Volume { name: "C:".into(), total: 500 * GIB, free: drive_free }],
            unreadable: vec![],
            image_problems: vec![],
            wsl: Wsl { used: 100 * GIB, total: 300 * GIB, free: 200 * GIB, image: Some(400), image_drive: Some("C:".into()), image_path: Some("/mnt/c/Users/u/ext4.vhdx".into()) },
        })
    }

    fn seed_disks(s: &Arc<Storage>, d: Arc<Disks>) {
        let mut g = s.disks.lock().unwrap();
        g.t = when::now();
        g.v = Some(Ok(d));
    }

    #[test]
    fn the_loop_scans_the_drives_that_are_missing_stale_or_asked_for_and_waits_after_a_failure() {
        let fake = Arc::new(Fake::new());
        *fake.win.lock().unwrap() = Ok(win_json());
        let d = scratch("win-loop");
        std::fs::create_dir_all(d.join("state")).unwrap();
        let cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        let clock = Arc::new(Mutex::new(1.0e9));
        let c2 = Arc::clone(&clock);
        let s = Arc::new(Storage::new(cfg, State::new(d.join("state")), d, Box::new(Arc::clone(&fake))).with_clock(move || *c2.lock().unwrap()));
        seed_disks(&s, disks(100 * GIB));
        let at = |t: f64| {
            *clock.lock().unwrap() = t;
            t
        };
        let t0 = 1.0e9;
        assert_eq!(s.windu_pass(at(t0)).unwrap(), ["C:"]); // no scan yet
        assert!(s.windu_pass(at(t0 + 60.0)).unwrap().is_empty()); // fresh
        s.request_windu(Some(vec!["C:".into()])).unwrap();
        assert_eq!(s.windu_pass(at(t0 + 61.0)).unwrap(), ["C:"]); // asked for
        assert_eq!(s.windu_pass(at(t0 + WINDU_MAX_AGE_S + 100.0)).unwrap(), ["C:"]); // stale
        // a failure: not tried again for 30 minutes, then tried
        *fake.win.lock().unwrap() = Err(Error::Other("python.exe exited 1".into()));
        let t1 = at(t0 + 3.0 * WINDU_MAX_AGE_S);
        let before = fake.calls.load(Ordering::SeqCst);
        assert!(s.windu_pass(t1).unwrap().is_empty());
        assert_eq!(fake.calls.load(Ordering::SeqCst), before + 1);
        assert!(s.windu_pass(at(t1 + 60.0)).unwrap().is_empty()); // too soon: no call
        assert_eq!(fake.calls.load(Ordering::SeqCst), before + 1);
        assert!(s.windu_pass(at(t1 + WINDU_RETRY_S + 100.0)).unwrap().is_empty()); // tried again (failed again)
        assert_eq!(fake.calls.load(Ordering::SeqCst), before + 2);
        assert_eq!(s.windu_status().unwrap()["C:"]["error"], "python.exe exited 1");
    }

    #[test]
    fn the_status_block_holds_volumes_wsl_breakdown_and_scans() {
        let fake = Arc::new(Fake::new());
        let (s, _) = storage("block", &fake);
        let b = s.disks_block(&disks(100 * GIB)).unwrap();
        assert_eq!(
            b,
            json!({"volumes": [{"name": "C:", "total": 500 * GIB, "free": 100 * GIB}],
                   "wsl": {"used": 100 * GIB, "total": 300 * GIB, "free": 200 * GIB, "image": 400, "image_drive": "C:", "image_path": "/mnt/c/Users/u/ext4.vhdx"},
                   "breakdown": null, "scans": {}, "floor": 16_106_127_360u64, "warn": 59_055_800_320u64})
        );
        let mut d = (*disks(1)).clone();
        d.wsl.image = None;
        d.wsl.image_drive = None;
        d.wsl.image_path = None;
        let b = s.disks_block(&d).unwrap();
        assert_eq!(b["wsl"], json!({"used": 100 * GIB, "total": 300 * GIB, "free": 200 * GIB, "image": null, "image_drive": null})); // no image_path key
        // a drive and an image folder that could not be read are named in the block (stage 5 merge review 2)
        d.unreadable = vec![("F:".into(), "statvfs failed: test".into())];
        d.image_problems = vec![("/mnt/c/Users/u/AppData".into(), "read_dir: denied".into())];
        let b = s.disks_block(&d).unwrap();
        assert_eq!(b["unreadable"], json!([{"name": "F:", "error": "statvfs failed: test"}]));
        assert_eq!(b["image_problems"], json!([{"path": "/mnt/c/Users/u/AppData", "error": "read_dir: denied"}]));
    }

    #[test]
    fn a_misnamed_scan_file_is_named_as_misnamed_and_a_good_one_is_not_mixed_up_with_it() {
        // stage 6 fix 4 (review item 10): windu-c.json was listed, then reported as "windu-C.json vanished while it was read"
        let fake = Arc::new(Fake::new());
        *fake.win.lock().unwrap() = Ok(win_json());
        let (s, d) = storage("misnamed-scan", &fake);
        s.win_scan("C:", None, None).unwrap();
        std::fs::write(d.join("state/windu-d.json"), "{}").unwrap();
        let st = s.windu_status().unwrap();
        assert!(st["C:"]["t"].is_f64(), "{st}");
        let e = st["D:"]["error"].as_str().unwrap_or_else(|| panic!("{st}"));
        assert!(e.contains("windu-d.json") && e.contains("misnamed") && !e.contains("vanished"), "{e}");
    }

    #[test]
    fn one_damaged_scan_file_is_shown_with_its_error_and_the_rest_of_the_block_stands() {
        // job.py `du_info` and `windu_load` read bad JSON as None (the drive left out); the review's run: an empty windu-D.json and
        // a damaged du.json stopped `job serve` and failed every sample
        let fake = Arc::new(Fake::new());
        *fake.win.lock().unwrap() = Ok(win_json());
        let (s, d) = storage("damaged-scans", &fake);
        s.win_scan("C:", None, None).unwrap();
        std::fs::write(d.join("state/windu-D.json"), "").unwrap();
        std::fs::write(d.join("state/du.json"), "{not json").unwrap();
        let b = s.disks_block(&disks(100 * GIB)).unwrap();
        assert!(b["scans"]["C:"]["t"].is_f64(), "the good drive is shown: {b}");
        assert!(b["scans"]["D:"]["error"].as_str().unwrap().contains("windu-D.json is not JSON"), "{b}");
        assert_eq!(b["breakdown"], Value::Null);
        assert!(b["breakdown_error"].as_str().unwrap().contains("du.json is not JSON"), "{b}");
        assert_eq!(b["volumes"][0]["name"], "C:");
    }

    #[test]
    fn the_disk_tree_joins_the_drive_scan_with_the_linux_tree() {
        let fake = Arc::new(Fake::new());
        *fake.win.lock().unwrap() = Ok(win_json());
        *fake.du_root.lock().unwrap() = Ok((du_text(&[("/", 300), ("/home", 100)]), String::new()));
        let (s, _) = storage("tree", &fake);
        seed_disks(&s, disks(100 * GIB));
        assert_eq!(s.disk_tree("C:").unwrap(), None); // not measured
        s.win_scan("C:", None, None).unwrap();
        let t = s.disk_tree("C:").unwrap().unwrap();
        // no du scan yet: the image file becomes "WSL disk image" without a Linux tree, and no `wsl_t`
        assert_eq!(t["tree"]["c"][1], json!({"n": "WSL disk image", "s": 400, "k": "wsl"}));
        assert_eq!(t["tree"]["c"][0]["k"], "win");
        assert!(t.get("wsl_t").is_none());
        let du = s.du_scan().unwrap();
        let t = s.disk_tree("C:").unwrap().unwrap();
        // du floor is 256 MiB so `/home` (100 bytes) is not in du.json; only `/`: used = min(300, 400) = 300, nothing listed, 100 empty
        assert_eq!(t["tree"]["c"][1], json!({"n": "WSL disk image", "s": 400, "k": "wsl", "c": [{"n": "empty space in the image", "s": 100, "k": "empty"}], "o": 300}));
        assert_eq!(t["wsl_t"], du["t"]);
        // a drive the image is not on is shown as it was measured
        s.win_scan("D:", None, None).unwrap();
        assert_eq!(s.disk_tree("D:").unwrap().unwrap()["tree"]["c"][1]["f"], true);
    }

    #[test]
    fn the_workspaces_view_joins_folders_with_sizes_and_lists_roots_before_the_first_scan() {
        let mut f = Fake::new();
        let d = scratch("ws-view");
        let (code, opt) = (d.join("Code"), d.join("opt"));
        f.folders.insert(code.display().to_string(), du_text(&[(&format!("{}/alpha", code.display()), 4096), (&code.display().to_string(), 8192)]));
        f.folders.insert(opt.display().to_string(), du_text(&[(&opt.display().to_string(), 10)]));
        let fake = Arc::new(f);
        std::fs::create_dir_all(d.join("state")).unwrap();
        std::fs::create_dir_all(code.join("alpha")).unwrap();
        std::fs::write(code.join("alpha/correspondence.md"), "x").unwrap();
        std::fs::create_dir_all(&opt).unwrap();
        let mut cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        cfg.project_roots = vec![code.clone()];
        cfg.opt_root = opt.clone();
        cfg.win_code = Some(d.join("wincode")); // absent: listed, no folders, no size
        let s = Arc::new(Storage::new(cfg, State::new(d.join("state")), d.clone(), Box::new(Arc::clone(&fake))));
        let v = s.workspaces_now().unwrap();
        assert_eq!((v["t"].clone(), v["sized_t"].clone()), (Value::Null, Value::Null));
        assert_eq!(v["roots"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect::<Vec<_>>(), ["WSL ~/Code", "Windows Code", "Shared builds ~/opt"]);
        s.refresh_sizes().unwrap();
        s.refresh_facts().unwrap();
        let v = s.workspaces_now().unwrap();
        assert!(v["t"].as_f64().unwrap() > 1.0e9 && v["sized_t"].as_f64().unwrap() > 1.0e9);
        let r0 = &v["roots"][0];
        assert_eq!((r0["id"].as_str(), r0["size"].as_u64()), (Some("wsl-code"), Some(8192)));
        assert_eq!(r0["items"][0]["name"], "alpha");
        assert_eq!((r0["items"][0]["size"].as_u64(), r0["items"][0]["corr"].as_bool(), r0["items"][0]["kind"].as_str()), (Some(4096), Some(true), Some("folder")));
        assert_eq!(v["roots"][1]["size"], Value::Null); // the absent Windows folder
        assert_eq!(v["roots"][2]["size"], 10);
    }

    #[test]
    fn a_failed_size_scan_shows_the_cause_on_its_root_and_the_view_stands() {
        struct Bad;
        impl Scanner for Bad {
            fn du_root(&self) -> Result<(String, String)> {
                unreachable!()
            }
            fn du_folders(&self, _: &Path) -> Result<(String, String)> {
                Ok((String::new(), "du: boom\n".into()))
            }
            fn windows(&self, _: &str, _: Option<&str>, _: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>> {
                unreachable!()
            }
        }
        let d = scratch("ws-bad");
        std::fs::create_dir_all(d.join("Code")).unwrap();
        let mut cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        cfg.project_roots = vec![d.join("Code")];
        cfg.opt_root = d.join("opt");
        let s = Storage::new(cfg, State::new(d.join("state")), d, Box::new(Bad));
        s.refresh_sizes().unwrap();
        let v = s.workspaces_now().unwrap();
        let root = &v["roots"][0];
        assert!(root["error"].as_str().unwrap().starts_with("folder sizes: du of "), "{v}");
        assert!(root["error"].as_str().unwrap().contains("printed nothing: du: boom"));
        assert!(v["roots"].as_array().unwrap().len() >= 2, "the other roots are listed");
    }

    /// A stand-in for `python.exe`: a shell script that answers the version probe, keeps what it was given, reports progress and prints a tree.
    fn fake_python(dir: &Path, body: &str) -> String {
        let p = dir.join("python.exe");
        crate::core::exe::write_exe(&p, format!("#!/bin/sh\nif [ \"$1\" = -I ] && [ \"$2\" = -c ]; then echo {}; exit 0; fi\n{body}", if body.contains("PYFALSE") { "False" } else { "True" }), 0o755).unwrap();
        p.display().to_string()
    }

    fn system_scanner(py: &str) -> SystemScanner {
        let cfg = Config::parse(None, "test", &|k| match k {
            "HOME" => Some("/nonexistent-home".to_string()),
            "JOB_WIN_PYTHON" => Some(py.to_string()),
            _ => None,
        })
        .unwrap();
        SystemScanner::new(&cfg)
    }

    #[test]
    fn the_real_scanner_pipes_winscan_to_the_python_and_reads_its_progress_and_tree() {
        let d = scratch("sys-scan");
        let py = fake_python(
            &d,
            "cat > \"$0.stdin\"\necho \"$*\" > \"$0.args\"\necho 'PROGRESS 40 3' >&2\necho 'a warning line' >&2\necho 'PROGRESS 80 5' >&2\necho '{\"tree\": {\"n\": \"C:\", \"s\": 1}}'\n",
        );
        let sc = system_scanner(&py);
        let seen = Mutex::new(vec![]);
        let out = sc.windows("C:\\", Some("C:\\x.vhdx"), &|b| seen.lock().unwrap().push(b)).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), r#"{"tree": {"n": "C:", "s": 1}}"#);
        assert_eq!(*seen.lock().unwrap(), [40, 80]);
        // the script winscan.py arrived on stdin, and the arguments are `-I - <drive root> --pin <path>`
        assert_eq!(std::fs::read_to_string(format!("{py}.stdin")).unwrap(), winscan::SCRIPT);
        assert_eq!(std::fs::read_to_string(format!("{py}.args")).unwrap().trim(), "-I - C:\\ --pin C:\\x.vhdx");
    }

    #[test]
    fn the_real_scanner_names_why_a_scan_or_a_python_failed() {
        let d = scratch("sys-scan-bad");
        let py = fake_python(&d, "echo boom >&2\nexit 3\n");
        let e = system_scanner(&py).windows("C:\\", None, &|_| {}).unwrap_err().to_string();
        assert_eq!(e, "winscan exited 3: boom");
        let py = fake_python(&d, "exit 0\n"); // no output at all
        assert_eq!(system_scanner(&py).windows("C:\\", None, &|_| {}).unwrap_err().to_string(), "winscan exited 0");
        let py = fake_python(&d, "# PYFALSE: an old Python\n");
        assert!(system_scanner(&py).windows("C:\\", None, &|_| {}).unwrap_err().to_string().contains("does not report Python 3.8 or newer"));
        assert!(system_scanner("/nonexistent/python.exe").windows("C:\\", None, &|_| {}).unwrap_err().to_string().contains("cannot run"));
    }

    #[test]
    fn windows_paths_come_from_mnt_paths() {
        assert_eq!(to_win_path(Path::new("/mnt/c/Users/u/x.vhdx")).as_deref(), Some("C:\\Users\\u\\x.vhdx"));
        assert_eq!(to_win_path(Path::new("/mnt/d")).as_deref(), Some("D:\\"));
        assert_eq!(to_win_path(Path::new("/mnt/cc/x")), None);
        assert_eq!(to_win_path(Path::new("/home/x")), None);
    }
}
