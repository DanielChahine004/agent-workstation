//! The state folder shared with Python: paths, atomic writes, `flock` locks, tolerant readers, the shadow write ban.
//!
//! Rule: every file system write, rename, remove, create and lock in the crate goes through this module, and every one of
//! them first checks the shadow flag.

use super::record::JobRecord;
use super::{Error, Result};
use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SHADOW: AtomicBool = AtomicBool::new(false);

/// Set the process-wide shadow flag. Call before any thread starts; it cannot be cleared.
pub fn set_shadow() {
    SHADOW.store(true, Ordering::SeqCst);
}

pub fn is_shadow() -> bool {
    SHADOW.load(Ordering::SeqCst)
}

fn guard(op: &'static str, path: &Path) -> Result<()> {
    if is_shadow() {
        Err(Error::Shadow { op, path: path.to_path_buf() })
    } else {
        Ok(())
    }
}

/// Refuse a write of any kind while the shadow flag is set: the first line of code that writes outside the helpers below (a backup
/// archive, a timer file moved aside) calls this, so the preview never writes even if a caller forgets its own check.
pub fn guard_write(op: &'static str, path: &Path) -> Result<()> {
    guard(op, path)
}

/// `rename`, refused in shadow mode.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    guard("rename", from)?;
    fs::rename(from, to).map_err(|e| Error::io("rename", from, e))
}

/// Refuse a unit action (start, stop, freeze, thaw) while the shadow flag is set. The back-end calls this first in each action.
pub fn guard_unit(op: &'static str, unit: &str) -> Result<()> {
    guard(op, Path::new(unit))
}

/// Paths of one state folder.
#[derive(Debug, Clone)]
pub struct State {
    dir: PathBuf,
}

impl State {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        State { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// `refusals.jsonl`: one line per memory refusal of `job run` and `job start` (job.py `log_refusal`); the bottleneck measurement
    /// counts them. A write failure never blocks the refusal itself: it is printed and counted as a fallback.
    pub fn log_refusal(&self, how: &str, project: Option<&str>, id: Option<&str>, why: &str) {
        use std::io::Write;
        let line = serde_json::json!({"t": (crate::core::when::now() * 10.0).round_ties_even() / 10.0, "how": how, "project": project, "id": id, "why": why});
        let path = self.dir.join("refusals.jsonl");
        // fallback: a refusal that cannot be logged is still a refusal, as Python
        if let Err(e) = open_append(&path).and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()).map_err(|e| Error::io("write", &path, e))) {
            crate::core::fallback::used("refusal log", e, "the refusal reported without a log line");
        }
    }
    pub fn jobs_dir(&self) -> PathBuf {
        self.dir.join("jobs")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }
    pub fn env_dir(&self) -> PathBuf {
        self.dir.join("env")
    }
    pub fn progress_dir(&self) -> PathBuf {
        self.dir.join("progress")
    }
    pub fn pyhook_dir(&self) -> PathBuf {
        self.dir.join("pyhook")
    }
    pub fn db_lock_path(&self) -> PathBuf {
        self.dir.join("db.lock")
    }
    pub fn gpu_lock_path(&self) -> PathBuf {
        self.dir.join("gpu.lock")
    }
    pub fn job_path(&self, id: &str) -> PathBuf {
        self.jobs_dir().join(format!("{id}.json"))
    }
    pub fn env_path(&self, id: &str) -> PathBuf {
        self.env_dir().join(format!("{id}.json"))
    }
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.logs_dir().join(format!("{id}.log"))
    }
    pub fn progress_path(&self, id: &str) -> PathBuf {
        self.progress_dir().join(format!("{id}.json"))
    }

    /// Create `jobs/`, `logs/`, `env/` (Python does this at import).
    pub fn ensure_dirs(&self) -> Result<()> {
        for d in [self.jobs_dir(), self.logs_dir(), self.env_dir()] {
            create_dir_all(&d)?;
        }
        Ok(())
    }

    /// Take `db.lock` (exclusive, blocking), the guard of every read-modify-write of job records.
    pub fn lock_db(&self) -> Result<DbGuard> {
        Ok(DbGuard(FileLock::acquire(&self.db_lock_path())?))
    }

    /// Write a job record. The `DbGuard` argument proves `db.lock` is held.
    pub fn write_job(&self, _held: &DbGuard, rec: &mut JobRecord) -> Result<()> {
        rec.before_write();
        write_atomic(&self.job_path(rec.id()), rec.to_text().as_bytes(), Mode::Default)
    }

    /// Read one job record; the error names the file.
    pub fn read_job(&self, id: &str) -> Result<JobRecord> {
        let p = self.job_path(id);
        let text = fs::read_to_string(&p).map_err(|e| Error::io("read", &p, e))?;
        JobRecord::parse(&text).map_err(|e| Error::Record(format!("{}: {e}", p.display())))
    }

    /// Like [`State::read_job`], but a record that does not exist is `None` (a pruned or never written job). Every other
    /// failure (bad JSON, permission, I/O) is an error that names the file.
    pub fn read_job_opt(&self, id: &str) -> Result<Option<JobRecord>> {
        match self.read_job(id) {
            Ok(r) => Ok(Some(r)),
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Python's `update(jid, **kw)`: under `db.lock`, read the record, change it, write it back. Returns the new record.
    pub fn update_job(&self, id: &str, change: impl FnOnce(&mut JobRecord)) -> Result<JobRecord> {
        let held = self.lock_db()?;
        let mut rec = self.read_job(id)?;
        change(&mut rec);
        self.write_job(&held, &mut rec)?;
        Ok(rec)
    }

    /// Write the secret env file of a job (mode 0600, atomic).
    pub fn write_env(&self, id: &str, env: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        let text = serde_json::to_string(env).expect("a JSON map always serialises");
        write_atomic(&self.env_path(id), super::pyjson::ascii_escape(&text).as_bytes(), Mode::Secret)
    }

    /// Read a job's env file as variable name -> value.
    pub fn read_env(&self, id: &str) -> Result<HashMap<String, String>> {
        let p = self.env_path(id);
        let text = fs::read_to_string(&p).map_err(|e| Error::io("read", &p, e))?;
        serde_json::from_str(&text).map_err(|e| Error::Record(format!("{}: not a name -> string map: {e}", p.display())))
    }
}

/// Proof that `db.lock` is held; the lock is released when this is dropped.
#[derive(Debug)]
pub struct DbGuard(#[allow(dead_code)] FileLock);

/// File mode of a written file.
#[derive(Debug, Clone, Copy)]
pub enum Mode {
    /// 0666 minus the umask (what Python's `write_text` gives); an existing file's mode is kept.
    Default,
    /// 0600 always.
    Secret,
}

#[cfg(target_os = "linux")]
fn tid() -> u32 {
    rustix::thread::gettid().as_raw_nonzero().get() as u32
}

/// No `gettid` on macOS: a number that differs between the live threads of this process.
#[cfg(not(target_os = "linux"))]
fn tid() -> u32 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish() as u32
}

/// Atomic write: temp file `<name>.<pid>.<tid>.tmp` in the same folder, then `rename`.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: Mode) -> Result<()> {
    guard("write", path)?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| Error::Other(format!("bad file name {}", path.display())))?;
    let tmp = path.with_file_name(format!("{name}.{}.{}.tmp", std::process::id(), tid()));
    let keep = match mode {
        Mode::Default => match fs::metadata(path) {
            Ok(m) => Some(m.mode() & 0o7777),
            // fallback: a file that does not exist yet gets the default mode
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io("stat", path, e)),
        },
        Mode::Secret => None,
    };
    let go = || -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(match mode {
                Mode::Default => 0o666,
                Mode::Secret => 0o600,
            })
            .open(&tmp)?;
        if let Some(m) = keep {
            f.set_permissions(fs::Permissions::from_mode(m))?;
        }
        f.write_all(bytes)?;
        drop(f);
        fs::rename(&tmp, path)
    };
    go().map_err(|e| {
        // fallback: cleanup of a temp file after a failed write; the write error is returned
        let _ = fs::remove_file(&tmp);
        Error::io("write", path, e)
    })
}

/// Append bytes to a file, creating it.
pub fn append(path: &Path, bytes: &[u8]) -> Result<()> {
    guard("append to", path)?;
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| Error::io("append to", path, e))
}

/// Open a file for appending (a job's log), creating it.
pub fn open_append(path: &Path) -> Result<File> {
    guard("open for append", path)?;
    OpenOptions::new().append(true).create(true).open(path).map_err(|e| Error::io("open for append", path, e))
}

pub fn create_dir_all(path: &Path) -> Result<()> {
    guard("create", path)?;
    fs::create_dir_all(path).map_err(|e| Error::io("create", path, e))
}

/// Remove a file; a file that is already gone is fine (Python's `unlink(missing_ok=True)`). Returns whether one was removed.
pub fn remove_file(path: &Path) -> Result<bool> {
    guard("remove", path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io("remove", path, e)),
    }
}

/// Remove an empty folder. A folder that is gone or not empty is left alone (returns false); any other failure is an error.
pub fn remove_dir_if_empty(path: &Path) -> Result<bool> {
    guard("remove", path)?;
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        // fallback: uninstall removes only the folders it created, and only when empty; others keep their files
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(e) => Err(Error::io("remove", path, e)),
    }
}

/// An exclusive `flock` on a file, held until dropped. The file is created if absent and never replaced or deleted.
#[derive(Debug)]
pub struct FileLock {
    _file: File,
}

fn open_lock(path: &Path) -> Result<File> {
    guard("lock", path)?;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o666)
        .open(path)
        .map_err(|e| Error::io("open lock", path, e))
}

impl FileLock {
    /// Block until the lock on the folder `dir` itself is ours: an existing folder is locked, so no lock file is left behind
    /// in it (the tree's `plan/`, which sessions commit).
    pub fn acquire_dir(dir: &Path) -> Result<Self> {
        guard("lock", dir)?;
        let f = File::open(dir).map_err(|e| Error::io("open lock", dir, e))?;
        loop {
            match flock(&f, FlockOperation::LockExclusive) {
                Ok(()) => return Ok(FileLock { _file: f }),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(Error::io("lock", dir, e.into())),
            }
        }
    }

    /// Block until the lock is ours.
    pub fn acquire(path: &Path) -> Result<Self> {
        let f = open_lock(path)?;
        loop {
            match flock(&f, FlockOperation::LockExclusive) {
                Ok(()) => return Ok(FileLock { _file: f }),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(Error::io("lock", path, e.into())),
            }
        }
    }

    /// Take the lock if it is free now (`LOCK_EX|LOCK_NB`); `None` if another process holds it.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        let f = open_lock(path)?;
        loop {
            match flock(&f, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(FileLock { _file: f })),
                Err(Errno::WOULDBLOCK) => return Ok(None),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(Error::io("lock", path, e.into())),
            }
        }
    }
}

/// Identity of a record file, as Python's cache key: (inode, mtime ns, size). Every write is a rename, so a new inode.
type FileKey = (u64, i64, u64);

/// Cache of the job directory: a file is read again only when its identity changes. Keeps the parsed record, shared through an `Arc`.
#[derive(Debug, Default)]
pub struct JobCache {
    dir: Option<PathBuf>,
    files: HashMap<String, (FileKey, Arc<JobRecord>)>,
    /// Consecutive scans in which a file that read well before failed to read; a file in this map is shown from its last good copy.
    failing: HashMap<String, u32>,
    parses: u64,
}

/// Scans in a row that a once-good record may fail before the scan reports it: one is a record caught half-written, two is damage.
const TORN_SCANS: u32 = 2;

/// Result of one scan of `jobs/`.
#[derive(Debug)]
pub struct Scan<R = JobRecord> {
    /// Every readable record, oldest submitted first.
    pub jobs: Vec<R>,
    /// Files ending in `.json` that could not be read or are not job records.
    pub bad_records: usize,
    /// `(file name, cause)` of each of those files.
    pub bad_files: Vec<(String, String)>,
}

impl JobCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many record files were parsed so far (a file that fails to read counts each scan).
    pub fn parses(&self) -> u64 {
        self.parses
    }

    /// [`JobCache::scan_shared`] with a copy of every record for the caller to change.
    pub fn scan(&mut self, state: &State) -> Result<Scan> {
        let s = self.scan_shared(state)?;
        Ok(Scan { jobs: s.jobs.iter().map(|r| JobRecord::clone(r)).collect(), bad_records: s.bad_records, bad_files: s.bad_files })
    }

    /// Scan `jobs/`. A missing folder is an empty list (a fresh state); any other failure is an error. A file unchanged since the
    /// last scan costs one `stat`: its parsed record is shared, not parsed or copied again.
    pub fn scan_shared(&mut self, state: &State) -> Result<Scan<Arc<JobRecord>>> {
        let dir = state.jobs_dir();
        if self.dir.as_deref() != Some(&dir) {
            self.files.clear();
            self.failing.clear();
            self.dir = Some(dir.clone());
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.files.clear();
                self.failing.clear();
                return Ok(Scan { jobs: vec![], bad_records: 0, bad_files: vec![] });
            }
            Err(e) => return Err(Error::io("list", &dir, e)),
        };
        let mut new: HashMap<String, (FileKey, Arc<JobRecord>)> = HashMap::with_capacity(self.files.len());
        let mut failing: HashMap<String, u32> = HashMap::new();
        let (mut jobs, mut bad) = (Vec::new(), Vec::new());
        for e in entries {
            let e = e.map_err(|e| Error::io("list", &dir, e))?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            let read = || -> std::io::Result<(FileKey, Option<String>)> {
                let md = e.metadata()?;
                let key = (md.ino(), md.mtime() * 1_000_000_000 + md.mtime_nsec(), md.len());
                match self.files.get(&name) {
                    Some((k, _)) if *k == key => Ok((key, None)),
                    _ => Ok((key, Some(fs::read_to_string(e.path())?))),
                }
            };
            let got = read();
            // every file that is not the unchanged one already held is a parse (or a failed try)
            self.parses += u64::from(!matches!(got, Ok((_, None))));
            let parsed = got.map_err(|e| e.to_string()).and_then(|(key, fresh)| match fresh {
                Some(text) => JobRecord::parse(&text).map(|rec| (key, Arc::new(rec))).map_err(|e| e.to_string()),
                None => Ok((key, Arc::clone(&self.files[&name].1))),
            });
            match parsed {
                Ok((key, rec)) => {
                    jobs.push(Arc::clone(&rec));
                    new.insert(name, (key, rec));
                }
                Err(cause) => match self.files.get(&name) {
                    // A file caught half-written (or briefly unreadable): the last good copy stands in until the file reads again;
                    // its old identity stays in the cache, so the next scan reads the file afresh. A file that never read well, or
                    // that has failed TORN_SCANS scans in a row, counts as a bad record (the stale copy is still listed, and the
                    // cause says so).
                    Some((old_key, old_rec)) => {
                        crate::core::fallback::used("job record", format!("{name}: {cause}"), "its last good copy");
                        let n = self.failing.get(&name).copied().unwrap_or(0) + 1; // fallback: a file not failing before has failed no scan yet
                        failing.insert(name.clone(), n);
                        if n >= TORN_SCANS {
                            bad.push((name.clone(), format!("{cause} (failed {n} scans in a row; the job is shown from its last good copy)")));
                        }
                        jobs.push(Arc::clone(old_rec));
                        new.insert(name, (*old_key, Arc::clone(old_rec)));
                    }
                    None => bad.push((name, cause)),
                },
            }
        }
        self.files = new;
        self.failing = failing;
        jobs.sort_by(|a, b| a.submitted().total_cmp(&b.submitted()));
        Ok(Scan { jobs, bad_records: bad.len(), bad_files: bad })
    }
}

/// Every job record, oldest first, with the count of unreadable files (one-shot scan, no cache).
pub fn all_jobs(state: &State) -> Result<Scan> {
    let mut cache = JobCache::new();
    let s = cache.scan_shared(state)?;
    drop(cache); // each record now has one holder, so it moves out without a copy
    Ok(Scan { jobs: s.jobs.into_iter().map(Arc::unwrap_or_clone).collect(), bad_records: s.bad_records, bad_files: s.bad_files })
}

/// Identity of a file whose record [`PickCache`] keeps. The change time is in it because a write in place can keep inode, size and
/// (put back by `cp -p` and the like) modification time; nothing can set the change time back.
#[derive(Debug, PartialEq, Eq)]
struct PickKey {
    ino: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    size: u64,
}

/// A file changed less than this ago is read again at the next scan: two writes within one tick of the file system's clock can leave
/// the same [`PickKey`] (the second temp file may get the freed inode). Two seconds covers file systems that keep whole seconds.
const SETTLE: Duration = Duration::from_secs(2);

/// The records a caller picks, kept parsed from scan to scan: a repeat scan costs one `stat` a file, and only a file that changed is
/// read and parsed. For a request that wants a few of thousands of records.
#[derive(Debug)]
pub struct PickCache {
    pick: fn(&JobRecord) -> bool,
    dir: Option<PathBuf>,
    /// Each file's identity and its record; `None` for one `pick` passed over.
    files: HashMap<String, (PickKey, Option<JobRecord>)>,
    settle: Duration,
    reads: u64,
}

impl PickCache {
    pub fn new(pick: fn(&JobRecord) -> bool) -> Self {
        PickCache { pick, dir: None, files: HashMap::new(), settle: SETTLE, reads: 0 }
    }

    /// How many record files were read so far.
    pub fn reads(&self) -> u64 {
        self.reads
    }

    /// The picked records, the same and in the same order as [`all_jobs`] lists them. A file that cannot be read or is no job
    /// record is left out, as there, and read again at the next scan.
    pub fn scan(&mut self, state: &State) -> Result<Vec<JobRecord>> {
        let dir = state.jobs_dir();
        if self.dir.as_deref() != Some(&dir) {
            self.files.clear();
            self.dir = Some(dir.clone());
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.files.clear();
                return Ok(vec![]);
            }
            Err(e) => return Err(Error::io("list", &dir, e)),
        };
        // taken before the first stat, so an age is never overstated
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| Error::Other(format!("the clock is before 1970: {e}")))?;
        let settled_before = now.as_nanos() as i64 - self.settle.as_nanos() as i64;
        let mut new = HashMap::with_capacity(self.files.len());
        let mut jobs = Vec::new();
        for e in entries {
            let e = e.map_err(|e| Error::io("list", &dir, e))?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            // fallback: a file gone since the listing is no record, as in `all_jobs`
            let Ok(md) = e.metadata() else { continue };
            let key = PickKey { ino: md.ino(), mtime_ns: md.mtime() * 1_000_000_000 + md.mtime_nsec(), ctime_ns: md.ctime() * 1_000_000_000 + md.ctime_nsec(), size: md.len() };
            let settled = key.ctime_ns <= settled_before;
            let rec = match self.files.remove(&name) {
                Some((k, rec)) if k == key => rec,
                _ => {
                    self.reads += 1;
                    // fallback: an unreadable file is no record, as in `all_jobs`
                    let Ok(text) = fs::read_to_string(e.path()) else { continue };
                    // fallback: a damaged record is left out, as in `all_jobs`; `job ls` reports it
                    let Ok(rec) = JobRecord::parse(&text) else { continue };
                    Some(rec).filter(|r| (self.pick)(r))
                }
            };
            jobs.extend(rec.clone());
            if settled {
                new.insert(name, (key, rec));
            }
        }
        self.files = new;
        jobs.sort_by(|a, b| a.submitted().total_cmp(&b.submitted()));
        Ok(jobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn rec(id: &str, state: &str, submitted: f64) -> JobRecord {
        JobRecord::parse(&format!(r#"{{"id":"{id}","state":"{state}","submitted":{submitted}}}"#)).unwrap()
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let d = scratch("atomic");
        let p = d.join("a.json");
        write_atomic(&p, b"one", Mode::Default).unwrap();
        write_atomic(&p, b"two", Mode::Default).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two");
        let names: Vec<_> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    #[test]
    fn default_mode_is_kept_and_secret_is_0600() {
        let d = scratch("modes");
        let p = d.join("rec.json");
        fs::write(&p, "x").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&p, b"y", Mode::Default).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o640);
        let q = d.join("env.json");
        fs::write(&q, "x").unwrap();
        fs::set_permissions(&q, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&q, b"{}", Mode::Secret).unwrap();
        assert_eq!(fs::metadata(&q).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_pick_cache_reads_a_file_again_only_when_it_changed() {
        let st = State::new(scratch("pick"));
        st.ensure_dirs().unwrap();
        let put = |r: &JobRecord| write_atomic(&st.job_path(r.id()), format!(r#"{{"id":"{}","state":"{}","submitted":{}}}"#, r.id(), r.state(), r.submitted()).as_bytes(), Mode::Default).unwrap();
        put(&rec("b", "running", 2.0));
        put(&rec("a", "running", 1.0));
        put(&rec("c", "done", 3.0));
        fs::write(st.job_path("bad"), "{").unwrap();
        let mut cache = PickCache::new(JobRecord::is_live);
        cache.settle = Duration::ZERO;
        let ids = |v: Vec<JobRecord>| v.iter().map(|j| j.id().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(cache.scan(&st).unwrap()), ["a", "b"]);
        assert_eq!(cache.reads(), 4);
        // only the damaged file is read again
        assert_eq!(ids(cache.scan(&st).unwrap()), ["a", "b"]);
        assert_eq!(cache.reads(), 5);
        put(&rec("c", "running", 3.0));
        fs::remove_file(st.job_path("a")).unwrap();
        assert_eq!(ids(cache.scan(&st).unwrap()), ["b", "c"]);
        assert_eq!(cache.reads(), 7);
    }

    #[test]
    fn a_pick_cache_sees_a_rewrite_that_keeps_inode_size_and_mtime() {
        let st = State::new(scratch("pick_inplace"));
        st.ensure_dirs().unwrap();
        let path = st.job_path("a");
        fs::write(&path, r#"{"id":"a","state":"running","submitted":1}"#).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let mut cache = PickCache::new(JobRecord::is_live);
        cache.settle = Duration::ZERO;
        assert_eq!(cache.scan(&st).unwrap()[0].state(), "running");
        std::thread::sleep(Duration::from_millis(50)); // past one tick of the file system's clock
        fs::write(&path, r#"{"id":"a","state":"queued_","submitted":1}"#).unwrap();
        File::options().write(true).open(&path).unwrap().set_times(fs::FileTimes::new().set_modified(mtime)).unwrap();
        assert_eq!(cache.scan(&st).unwrap().iter().map(|j| j.state().to_string()).collect::<Vec<_>>(), Vec::<String>::new());
    }

    #[test]
    fn a_pick_cache_reads_a_file_changed_just_now_again() {
        let st = State::new(scratch("pick_fresh"));
        st.ensure_dirs().unwrap();
        fs::write(st.job_path("a"), r#"{"id":"a","state":"running","submitted":1}"#).unwrap();
        let mut cache = PickCache::new(JobRecord::is_live);
        cache.scan(&st).unwrap();
        cache.scan(&st).unwrap();
        assert_eq!(cache.reads(), 2);
    }

    #[test]
    fn a_pick_cache_shared_by_threads_gives_each_the_whole_list() {
        let st = State::new(scratch("pick_threads"));
        st.ensure_dirs().unwrap();
        for i in 0..200 {
            fs::write(st.job_path(&format!("j{i}")), format!(r#"{{"id":"j{i}","state":"running","submitted":{i}}}"#)).unwrap();
        }
        let cache = std::sync::Mutex::new(PickCache::new(JobRecord::is_live));
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| assert_eq!(cache.lock().unwrap().scan(&st).unwrap().len(), 200));
            }
        });
    }

    // Expected values: the records written here; a shared record is the same allocation while its file is unchanged.
    #[test]
    fn a_kept_cache_drops_deleted_records_and_rereads_every_replaced_one() {
        let st = State::new(scratch("cache_churn"));
        st.ensure_dirs().unwrap();
        let mut c = JobCache::new();
        let put = |id: &str, state: &str| write_atomic(&st.job_path(id), format!(r#"{{"id":"{id}","state":"{state}","submitted":1}}"#).as_bytes(), Mode::Default).unwrap();
        for round in 0..50 {
            put(&format!("new{round}"), "done");
            if round > 0 {
                remove_file(&st.job_path(&format!("new{}", round - 1))).unwrap();
            }
            assert_eq!(c.scan_shared(&st).unwrap().jobs.len(), 1);
            assert_eq!(c.files.len(), 1, "round {round}: a deleted record leaves the cache");
        }
        // same size and modification time, replaced by rename (another inode): read again
        put("a", "done");
        let mtime = fs::metadata(st.job_path("a")).unwrap().modified().unwrap();
        c.scan_shared(&st).unwrap();
        put("a", "lost");
        File::options().write(true).open(st.job_path("a")).unwrap().set_times(fs::FileTimes::new().set_modified(mtime)).unwrap();
        let state_of = |c: &mut JobCache| c.scan_shared(&st).unwrap().jobs.iter().find(|j| j.id() == "a").map(|j| j.state().to_string());
        assert_eq!(state_of(&mut c).as_deref(), Some("lost"));
        // a clock gone backwards: an older modification time is still a change
        put("a", "done");
        File::options().write(true).open(st.job_path("a")).unwrap().set_times(fs::FileTimes::new().set_modified(mtime - Duration::from_secs(3600))).unwrap();
        assert_eq!(state_of(&mut c).as_deref(), Some("done"));
        // unreadable, then readable: the last good copy, then the new text
        put("a", "lost");
        fs::set_permissions(st.job_path("a"), fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(st.job_path("a")).is_err() {
            // (a superuser reads it all the same: then there is nothing to see here)
            assert_eq!(state_of(&mut c).as_deref(), Some("done"));
            assert_eq!(c.scan_shared(&st).unwrap().bad_records, 1, "failed twice in a row");
        }
        fs::set_permissions(st.job_path("a"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(state_of(&mut c).as_deref(), Some("lost"));
        // an unchanged file is shared, not parsed or copied again
        let one = c.scan_shared(&st).unwrap().jobs;
        let parses = c.parses();
        let two = c.scan_shared(&st).unwrap().jobs;
        assert!(one.iter().zip(&two).all(|(a, b)| Arc::ptr_eq(a, b)));
        assert_eq!(c.parses(), parses);
    }

    #[test]
    fn write_failure_names_the_path() {
        let d = scratch("nodir");
        let e = write_atomic(&d.join("missing").join("a.json"), b"x", Mode::Default).unwrap_err();
        assert!(e.to_string().contains("missing"), "{e}");
    }

    #[test]
    fn update_job_round_trip_keeps_unknown_keys() {
        let st = State::new(scratch("update"));
        st.ensure_dirs().unwrap();
        let mut r = rec("1217-110000-ab05", "starting", 5.0);
        r.set("future", serde_json::json!({"a": [1, null]}));
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut r).unwrap();
        drop(g);
        let new = st.update_job("1217-110000-ab05", |r| r.set("state", "running")).unwrap();
        assert_eq!(new.state(), "running");
        let back = st.read_job("1217-110000-ab05").unwrap();
        assert_eq!(back.get("future").unwrap().to_string(), r#"{"a":[1,null]}"#);
        assert_eq!(back.state(), "running");
    }

    #[test]
    fn missing_job_is_an_error_naming_the_file() {
        let st = State::new(scratch("missing_job"));
        st.ensure_dirs().unwrap();
        let e = st.read_job("0101-000000-0000").unwrap_err();
        assert!(e.to_string().contains("0101-000000-0000.json"), "{e}");
    }

    #[test]
    fn db_lock_excludes_a_second_holder() {
        let d = scratch("lock");
        let p = d.join("db.lock");
        let a = FileLock::try_acquire(&p).unwrap().expect("free lock is taken");
        assert!(FileLock::try_acquire(&p).unwrap().is_none(), "held lock must refuse");
        drop(a);
        // A test beside this one that starts a program holds a copy of the lock's descriptor from its fork until its exec,
        // so the release shows a moment later; the lock must be free well within a second.
        let t0 = std::time::Instant::now();
        while FileLock::try_acquire(&p).unwrap().is_none() {
            assert!(t0.elapsed() < std::time::Duration::from_secs(2), "released lock is free");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn scan_sorts_counts_bad_and_ignores_temp_files() {
        let st = State::new(scratch("scan"));
        st.ensure_dirs().unwrap();
        let g = st.lock_db().unwrap();
        for (id, t) in [("0102-000000-0002", 20.0), ("0101-000000-0001", 10.0), ("0103-000000-0003", 30.0)] {
            st.write_job(&g, &mut rec(id, "done", t)).unwrap();
        }
        drop(g);
        fs::write(st.jobs_dir().join("bad.json"), "{not json").unwrap();
        fs::write(st.jobs_dir().join("arr.json"), "[]").unwrap();
        fs::write(st.jobs_dir().join("0104-000000-0004.json.123.4.tmp"), "{}").unwrap();
        let scan = all_jobs(&st).unwrap();
        let ids: Vec<_> = scan.jobs.iter().map(|j| j.id().to_string()).collect();
        assert_eq!(ids, ["0101-000000-0001", "0102-000000-0002", "0103-000000-0003"]);
        assert_eq!(scan.bad_records, 2);
    }

    #[test]
    fn a_record_damaged_after_a_good_read_is_reported_from_the_second_scan_on_and_its_old_copy_still_shown() {
        // stage 6 fix 4: the damaged file kept showing its old copy with no error for as long as it stayed damaged
        let st = State::new(scratch("torn-stays"));
        st.ensure_dirs().unwrap();
        let mut c = JobCache::new();
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut rec("0101-000001-aaaa", "done", 1.0)).unwrap();
        drop(g);
        assert_eq!(c.scan(&st).unwrap().bad_records, 0);
        fs::write(st.job_path("0101-000001-aaaa"), r#"{"id":"0101-000001-aaaa","sta"#).unwrap();
        let one = c.scan(&st).unwrap();
        assert_eq!((one.bad_records, one.jobs.len()), (0, 1), "one failed scan may be a half-written record");
        let two = c.scan(&st).unwrap();
        assert_eq!((two.bad_records, two.jobs.len()), (1, 1), "still listed from its last good copy, and reported");
        assert_eq!(two.bad_files[0].0, "0101-000001-aaaa.json");
        assert!(two.bad_files[0].1.contains("not JSON") && two.bad_files[0].1.contains("last good copy"), "{:?}", two.bad_files);
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut rec("0101-000001-aaaa", "done", 1.0)).unwrap();
        drop(g);
        assert_eq!(c.scan(&st).unwrap().bad_records, 0, "whole again");
    }

    #[test]
    fn cache_sees_a_rewrite() {
        let st = State::new(scratch("cache"));
        st.ensure_dirs().unwrap();
        let mut c = JobCache::new();
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut rec("0101-000000-0001", "running", 1.0)).unwrap();
        assert_eq!(c.scan(&st).unwrap().jobs[0].state(), "running");
        st.write_job(&g, &mut rec("0101-000000-0001", "done", 1.0)).unwrap();
        assert_eq!(c.scan(&st).unwrap().jobs[0].state(), "done");
        remove_file(&st.job_path("0101-000000-0001")).unwrap();
        assert!(c.scan(&st).unwrap().jobs.is_empty());
    }

    #[test]
    fn missing_jobs_folder_is_an_empty_state() {
        let st = State::new(scratch("fresh"));
        let scan = all_jobs(&st).unwrap();
        assert!(scan.jobs.is_empty() && scan.bad_records == 0);
    }

    #[test]
    fn env_file_is_secret_and_reads_back() {
        let st = State::new(scratch("env"));
        st.ensure_dirs().unwrap();
        let mut m = serde_json::Map::new();
        m.insert("A".into(), "1".into());
        st.write_env("0101-000000-0001", &m).unwrap();
        assert_eq!(fs::metadata(st.env_path("0101-000000-0001")).unwrap().mode() & 0o777, 0o600);
        assert_eq!(st.read_env("0101-000000-0001").unwrap()["A"], "1");
    }

    #[test]
    fn remove_missing_is_ok_and_reported() {
        let d = scratch("rm");
        assert!(!remove_file(&d.join("nope")).unwrap());
        fs::write(d.join("x"), "").unwrap();
        assert!(remove_file(&d.join("x")).unwrap());
    }

    #[test]
    fn a_bad_record_is_named_with_its_cause_not_only_counted() {
        // stage 5 merge review 2: the status said `bad_records: 2` and named neither file
        let d = scratch("bad-records");
        let st = State::new(d.clone());
        fs::create_dir_all(st.dir().join("jobs")).unwrap();
        fs::write(st.dir().join("jobs/0101-000001-aaaa.json"), r#"{"id":"0101-000001-aaaa","state":"done","submitted":1.0}"#).unwrap();
        fs::write(st.dir().join("jobs/0101-000003-cccc.json"), r#"{"id":"0101-000003-cccc","state":"#).unwrap();
        fs::write(st.dir().join("jobs/0101-000004-dddd.json"), r#"{"id":"0101-000004-dddd"}"#).unwrap();
        let scan = all_jobs(&st).unwrap();
        assert_eq!((scan.jobs.len(), scan.bad_records), (1, 2));
        let names: Vec<&str> = scan.bad_files.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.contains(&"0101-000003-cccc.json") && names.contains(&"0101-000004-dddd.json"), "{names:?}");
        assert!(scan.bad_files.iter().all(|(_, why)| !why.is_empty()), "{:?}", scan.bad_files);
    }
}
