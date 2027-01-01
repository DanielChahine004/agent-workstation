//! cgroup v2 readings (Linux): what a job's cgroup holds and has used.

use super::memcheck::HeldBytes;
use crate::core::{Error, Result};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const ROOT: &str = "/sys/fs/cgroup";

/// Absolute folder of a cgroup path like `/user.slice/.../job-X.service`.
pub fn dir(rel: &str) -> PathBuf {
    Path::new(ROOT).join(rel.trim_start_matches('/'))
}

/// The cgroup of this process (the `0::` line of `/proc/self/cgroup`); an error when there is none.
pub fn own() -> Result<String> {
    let p = Path::new("/proc/self/cgroup");
    let t = std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?;
    own_from(&t).ok_or_else(|| Error::Other("/proc/self/cgroup has no `0::` line (cgroup v2 is required)".into()))
}

pub fn own_from(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_string)
}

/// `key value` lines (`cpu.stat`, `memory.stat`, `memory.events`) as a map; a line that is not that is an error.
pub fn parse_kv(text: &str, what: &Path) -> Result<HashMap<String, u64>> {
    let mut m = HashMap::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let bad = || Error::Other(format!("{}: unreadable line {line:?}", what.display()));
        let k = it.next().ok_or_else(bad)?;
        let v = it.next().ok_or_else(bad)?.parse::<u64>().map_err(|_| bad())?;
        m.insert(k.to_string(), v);
    }
    Ok(m)
}

pub fn read_kv(p: &Path) -> Result<HashMap<String, u64>> {
    let t = std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?;
    parse_kv(&t, p)
}

/// First number of a one-value file; None if the file is gone (the job has ended). A file that exists but cannot be read, or
/// holds no number, is also None, logged and counted as a fallback.
fn read_num(p: &Path) -> Option<u64> {
    let t = match std::fs::read_to_string(p) {
        Ok(t) => t,
        // fallback: a cgroup file that is gone means the job has ended, as Python
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            crate::core::fallback::used("cgroup reading", format!("{}: {e}", p.display()), "no reading");
            return None;
        }
    };
    match t.split_whitespace().next().map(str::parse::<u64>) {
        Some(Ok(n)) => Some(n),
        _ => {
            crate::core::fallback::used_once(&p.display().to_string(), "cgroup reading", format!("{}: no number in {t:?}", p.display()), "no reading");
            None
        }
    }
}

/// Like `read_kv`, but None when the file is gone; any other failure is logged and counted, then also None.
fn read_kv_or_gone(p: &Path) -> Option<HashMap<String, u64>> {
    match read_kv(p) {
        Ok(m) => Some(m),
        // fallback: a cgroup file that is gone means the job has ended, as Python
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            crate::core::fallback::used("cgroup reading", e, "no reading");
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub cpu_usec: u64,
    pub mem: Option<u64>,
    pub mem_peak: Option<u64>,
    pub pids: Option<u64>,
    /// `cpu.pressure` totals in usec: "some" = wall time any of the cgroup's threads waited for a CPU, "full" = all of them did.
    pub cpu_some_usec: Option<u64>,
    pub cpu_full_usec: Option<u64>,
}

/// `(some, full)` totals of a `cpu.pressure` text (`some avg10=0.00 avg60=0.00 avg300=0.00 total=N`). A line that does not have that
/// form is an error; a kind that is absent is None (older kernels have no `full` line for cpu).
pub fn parse_pressure(text: &str) -> Result<(Option<u64>, Option<u64>)> {
    let (mut some, mut full) = (None, None);
    for line in text.lines() {
        let bad = || Error::Other(format!("cpu.pressure: unreadable line {line:?}"));
        let mut it = line.split_whitespace();
        let kind = it.next().ok_or_else(bad)?;
        let total = it.find_map(|kv| kv.strip_prefix("total=")).ok_or_else(bad)?.parse::<u64>().map_err(|_| bad())?;
        match kind {
            "some" => some = Some(total),
            "full" => full = Some(total),
            _ => return Err(bad()),
        }
    }
    Ok((some, full))
}

/// `cpu.pressure` of a cgroup: None when the file is gone or the kernel has no pressure files; any other failure is logged and counted.
fn read_pressure(d: &Path) -> (Option<u64>, Option<u64>) {
    let p = d.join("cpu.pressure");
    match std::fs::read_to_string(&p) {
        // fallback: a pressure file that does not parse gives no reading, as Python does
        Ok(t) => parse_pressure(&t).unwrap_or_else(|e| {
            // fallback: a pressure file that does not parse gives no reading, as Python's `except (OSError, ValueError, KeyError)`
            crate::core::fallback::used_once("cpu.pressure", "cpu pressure reading", e, "no reading");
            (None, None)
        }),
        // fallback: a cgroup that is gone, or a kernel without pressure files, gives no reading, as Python
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(e) => {
            crate::core::fallback::used_once("cpu.pressure", "cpu pressure reading", format!("{}: {e}", p.display()), "no reading");
            (None, None)
        }
    }
}

/// CPU time, memory, peak and process count of a cgroup; None when `cpu.stat` is unreadable (the cgroup is gone).
pub fn stats(rel: &str) -> Option<Stats> {
    let d = dir(rel);
    let cpu = read_kv_or_gone(&d.join("cpu.stat"))?;
    let (cpu_some_usec, cpu_full_usec) = read_pressure(&d);
    Some(Stats {
        // fallback: a key the kernel does not list counts as 0, as Python
        cpu_usec: cpu.get("usage_usec").copied().unwrap_or(0),
        mem: read_num(&d.join("memory.current")),
        mem_peak: read_num(&d.join("memory.peak")),
        pids: read_num(&d.join("pids.current")),
        cpu_some_usec,
        cpu_full_usec,
    })
}

/// `held` as an optional reading for memory admission: None when the cgroup is gone (the job ended); any other failure is
/// logged and counted as a fallback, then also None (the caller then keeps the job's whole need reserved).
pub fn held_or_gone(cg: &str, r: Result<u64>) -> Option<u64> {
    match r {
        Ok(n) => Some(n),
        // fallback: a cgroup that is gone holds no memory, as Python
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            crate::core::fallback::used_once(cg, "held memory of a cgroup", e, "its whole need kept reserved");
            None
        }
    }
}

/// Memory a cgroup holds that the kernel cannot drop: `anon + shmem` of `memory.stat`. Not `memory.current`, which also
/// counts page cache. An unreadable file is an error.
pub fn held(d: &Path) -> Result<u64> {
    let st = read_kv(&d.join("memory.stat"))?;
    // fallback: a key the kernel does not list counts as 0, as Python
    Ok(st.get("anon").copied().unwrap_or(0) + st.get("shmem").copied().unwrap_or(0))
}

/// Why the kernel cannot move the anonymous memory of the cgroup `rel` below `root` to swap, or None. `swaps`: the text of
/// `/proc/swaps`. A `memory.swap.max` of 0 on the cgroup or on any above it forbids it.
fn no_swap_for(root: &Path, rel: &str, swaps: &str) -> Result<Option<String>> {
    if swaps.lines().skip(1).all(|l| l.trim().is_empty()) {
        return Ok(Some("the machine has no swap".into()));
    }
    for d in root.join(rel.trim_start_matches('/')).ancestors().take_while(|d| *d != root) {
        let p = d.join("memory.swap.max");
        let max = std::fs::read_to_string(&p).map_err(|e| Error::io("read", &p, e))?;
        if max.trim() == "0" {
            return Ok(Some(format!("{} is 0", p.display())));
        }
    }
    Ok(None)
}

/// Ask the kernel to reclaim `bytes` of the cgroup `rel` below `root`, which swaps anonymous memory out. The write returns
/// once it is done. How much went is for the caller to read: the kernel answers "try again" also when it took nearly all.
pub fn reclaim(root: &Path, rel: &str, bytes: HeldBytes, swaps: &str) -> Result<()> {
    if let Some(why) = no_swap_for(root, rel, swaps)? {
        return Err(Error::Other(why));
    }
    let p = root.join(rel.trim_start_matches('/')).join("memory.reclaim");
    // not created when missing: a kernel without the file has no reclaim
    let mut f = std::fs::OpenOptions::new().write(true).open(&p).map_err(|e| Error::io("open", &p, e))?;
    match f.write(bytes.0.to_string().as_bytes()) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        Err(e) => Err(Error::io("write", &p, e)),
    }
}

/// The processes of the cgroup at `d` and of every cgroup below it, without `skip`. A cgroup below that has gone holds none;
/// any other failure to read is an error.
pub fn members(d: &Path, skip: i32) -> Result<Vec<i32>> {
    let procs = d.join("cgroup.procs");
    let text = std::fs::read_to_string(&procs).map_err(|e| Error::io("read", &procs, e))?;
    let mut out = vec![];
    for l in text.split_whitespace() {
        let pid: i32 = l.parse().map_err(|_| Error::Other(format!("{}: bad process id {l:?}", procs.display())))?;
        if pid != skip {
            out.push(pid);
        }
    }
    for e in std::fs::read_dir(d).map_err(|e| Error::io("read", d, e))? {
        let e = e.map_err(|e| Error::io("read", d, e))?;
        if e.file_type().map_err(|x| Error::io("read", &e.path(), x))?.is_dir() {
            match members(&e.path(), skip) {
                Ok(v) => out.extend(v),
                Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(x) => return Err(x),
            }
        }
    }
    Ok(out)
}

/// Threads of the cgroup that are running or ready to run right now (state `R`). None if the process list is unreadable.
pub fn runnable(rel: &str) -> Option<u64> {
    let procs = dir(rel).join("cgroup.procs");
    let pids = crate::core::fallback::gone(std::fs::read_to_string(&procs), "cgroup process list", &procs)?;
    let mut n = 0;
    for pid in pids.split_whitespace() {
        let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
        let Some(tasks) = crate::core::fallback::gone(std::fs::read_dir(&task_dir), "process thread list", &task_dir) else { continue };
        for t in tasks {
            let Some(t) = crate::core::fallback::gone(t, "process thread list", &task_dir) else { continue };
            let stat = PathBuf::from(format!("/proc/{pid}/task/{}/stat", t.file_name().to_string_lossy()));
            let Some(st) = crate::core::fallback::gone(std::fs::read(&stat), "thread state", &stat) else { continue };
            if let Some(i) = st.iter().rposition(|&b| b == b')') {
                if st.get(i + 2) == Some(&b'R') {
                    n += 1;
                }
            }
        }
    }
    Some(n)
}

/// Bytes read and written so far by the processes now in the cgroup (`rchar`, `wchar` of `/proc/PID/io`).
pub fn io(rel: &str) -> Option<(u64, u64)> {
    let procs = dir(rel).join("cgroup.procs");
    let pids = crate::core::fallback::gone(std::fs::read_to_string(&procs), "cgroup process list", &procs)?;
    let (mut r, mut w) = (0u64, 0u64);
    for pid in pids.split_whitespace() {
        let pid: i32 = pid.parse().expect("cgroup.procs holds one process id a line");
        let Some(t) = super::ptable::io_text(pid) else { continue };
        for line in t.lines() {
            if let Some((k, v)) = line.split_once(": ") {
                match (k, v.trim().parse::<u64>()) {
                    ("rchar", Ok(n)) => r += n,
                    ("wchar", Ok(n)) => w += n,
                    _ => {}
                }
            }
        }
    }
    Some((r, w))
}

/// `oom_kill` of `memory.events`: processes the kernel killed in the cgroup. A missing file counts 0 (the cgroup is gone). A
/// file that exists but cannot be read or parsed also counts 0, so the end of the job can still be recorded; that is logged
/// and counted as a fallback, never silent.
pub fn oom_kill(rel: &str) -> u64 {
    match read_kv(&dir(rel).join("memory.events")) {
        // fallback: a key the kernel does not list counts as 0, as Python
        Ok(m) => m.get("oom_kill").copied().unwrap_or(0),
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => {
            crate::core::fallback::used("out-of-memory check", e, "0 kills");
            0
        }
    }
}

/// `oom` of `memory.events.local` for the cgroup and every cgroup above it (the count of times that cgroup's own limit
/// was hit), keyed by cgroup path relative to the root.
pub fn oom_events(rel: &str) -> HashMap<PathBuf, u64> {
    let mut out = HashMap::new();
    let mut p = dir(rel);
    let root = Path::new(ROOT);
    while p != root && p.starts_with(root) {
        if let Some(m) = read_kv_or_gone(&p.join("memory.events.local")) {
            // fallback: a key the kernel does not list counts as 0, as Python
            out.insert(p.clone(), m.get("oom").copied().unwrap_or(0));
        }
        match p.parent() {
            Some(q) => p = q.to_path_buf(),
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_writes_the_amount_unless_swap_is_ruled_out_above() {
        const SWAPS: &str = "Filename Type Size Used Priority\n/dev/sda partition 8 0 -2\n";
        let root = crate::core::testutil::scratch("cg-reclaim");
        let d = root.join("jobs.slice/job-a.service");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("memory.swap.max"), "max\n").unwrap();
        std::fs::write(root.join("jobs.slice/memory.swap.max"), "max\n").unwrap();
        let asked = |swaps| reclaim(&root, "/jobs.slice/job-a.service", HeldBytes(1500), swaps);
        // no memory.reclaim: a kernel without it, and nothing is created
        assert!(asked(SWAPS).unwrap_err().to_string().contains("memory.reclaim"));
        assert!(!d.join("memory.reclaim").exists());
        std::fs::write(d.join("memory.reclaim"), "").unwrap();
        asked(SWAPS).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("memory.reclaim")).unwrap(), "1500");
        assert!(asked("Filename Type Size Used Priority\n").unwrap_err().to_string().contains("no swap"));
        // the unit may swap, the slice above may not
        std::fs::write(root.join("jobs.slice/memory.swap.max"), "0\n").unwrap();
        let e = asked(SWAPS).unwrap_err().to_string();
        assert!(e.contains("jobs.slice/memory.swap.max is 0"), "{e}");
    }

    #[test]
    fn cpu_pressure_totals() {
        // the kernel's format (Documentation/accounting/psi.rst): `some avg10=0.00 avg60=0.00 avg300=0.00 total=12345`
        let t = "some avg10=0.00 avg60=1.50 avg300=0.25 total=3000000\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1000000\n";
        assert_eq!(parse_pressure(t).unwrap(), (Some(3_000_000), Some(1_000_000)));
        assert_eq!(parse_pressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=7\n").unwrap(), (Some(7), None));
        assert_eq!(parse_pressure("").unwrap(), (None, None));
        assert!(parse_pressure("some avg10=0.00\n").is_err() && parse_pressure("some total=x\n").is_err() && parse_pressure("other total=1\n").is_err());
    }

    #[test]
    fn own_cgroup_line() {
        assert_eq!(own_from("12:cpu:/x\n0::/user.slice/a.service\n").as_deref(), Some("/user.slice/a.service"));
        assert_eq!(own_from("1:name=systemd:/x\n"), None);
    }

    #[test]
    fn kv_parse_and_error() {
        let m = parse_kv("usage_usec 150\nuser_usec 100\n", Path::new("cpu.stat")).unwrap();
        assert_eq!((m["usage_usec"], m["user_usec"]), (150, 100));
        let e = parse_kv("a b\n", Path::new("cpu.stat")).unwrap_err();
        assert!(e.to_string().contains("cpu.stat"), "{e}");
    }

    #[test]
    fn dir_joins_below_the_root() {
        assert_eq!(dir("/a/b"), Path::new("/sys/fs/cgroup/a/b"));
        assert_eq!(dir("a"), Path::new("/sys/fs/cgroup/a"));
    }

    // Linux only: cgroups
    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_a_cgroup_and_stats() {
        let me = own().unwrap();
        let s = stats(&me).expect("own cgroup has cpu.stat");
        assert!(s.cpu_usec > 0);
        assert!(held(&dir(&me)).is_ok());
    }
}
