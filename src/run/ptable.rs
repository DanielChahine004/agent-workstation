//! The process table the `Posix` back-end reads: Linux from `/proc`, macOS from one `ps` call per poll (design section 5).

use crate::core::{Error, Result};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("the Posix back-end reads the process table on Linux and macOS only");

/// One process.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    /// `R`, `S`, `T`, `Z` ... (first letter of the state).
    pub state: char,
    /// User + system CPU time of the process and of the children it has waited for.
    pub cpu_usec: u64,
    /// Resident memory in bytes.
    pub rss: u64,
    /// Start time as text: the same process always gives the same text, a process that reuses the pid does not.
    pub start: String,
    /// Session id (Linux). None where the process table gives none (macOS `ps` shows a kernel pointer, not an id).
    pub sid: Option<i32>,
}

/// Every process now. A process that exits while the table is read is left out; any other failure is an error.
pub fn snapshot() -> Result<Vec<Proc>> {
    snapshot_os()
}

/// The ids of every process below `root` (children, their children ...), not `root` itself.
pub fn descendants(all: &[Proc], root: i32) -> Vec<i32> {
    let mut out: Vec<i32> = vec![];
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for c in all.iter().filter(|c| c.ppid == p && c.pid != c.ppid) {
            if c.pid != root && !out.contains(&c.pid) {
                out.push(c.pid);
                frontier.push(c.pid);
            }
        }
    }
    out
}

/// A process that has not been reaped by its parent still shows in the table but runs nothing.
pub fn is_zombie(p: &Proc) -> bool {
    p.state == 'Z'
}

/// Memory the process holds that the kernel cannot drop, with memory shared with other processes (copy-on-write pages after a
/// fork) divided among them, so a tree counts each page once (Linux: `Pss_Anon + Pss_Shmem` of `smaps_rollup`; macOS: the
/// resident size).
pub fn held(p: &Proc) -> Result<u64> {
    held_os(p)
}

/// Threads of the process that run or are ready to run now.
pub fn runnable(p: &Proc) -> Result<u64> {
    runnable_os(p)
}

/// `(rchar, wchar)` of the process so far; None where the system keeps no such counters (macOS) or the process is gone.
pub fn io(p: &Proc) -> Result<Option<(u64, u64)>> {
    io_os(p)
}

/// The process's command line (program first). None when the process is gone.
pub fn cmdline(pid: i32) -> Result<Option<Vec<String>>> {
    cmdline_os(pid)
}

/// The process's short name. None when the process is gone.
pub fn name(pid: i32) -> Result<Option<String>> {
    name_os(pid)
}

/// The runner above `pid` (or `pid` itself): the nearest process whose command line ends in `_exec <job id>`.
pub fn runner_of(all: &[Proc], pid: i32) -> Result<Option<(i32, String)>> {
    let mut p = pid;
    for _ in 0..all.len() + 1 {
        if p <= 1 {
            return Ok(None);
        }
        if let Some(args) = cmdline(p)? {
            if let [.., verb, id] = args.as_slice() {
                if verb == "_exec" && crate::core::record::is_job_id(id) {
                    return Ok(Some((p, id.clone())));
                }
            }
        }
        match all.iter().find(|x| x.pid == p) {
            Some(x) => p = x.ppid,
            None => return Ok(None),
        }
    }
    Ok(None)
}

// ---- Linux ----

#[cfg(target_os = "linux")]
use std::path::Path;
// not Linux only: `io_text` is also built on macOS, where the cgroup code that calls it is compiled
use std::path::PathBuf;

use crate::core::fallback;

#[cfg(target_os = "linux")]
fn snapshot_os() -> Result<Vec<Proc>> {
    let dir = Path::new("/proc");
    let mut out = vec![];
    for e in std::fs::read_dir(dir).map_err(|e| Error::io("read", dir, e))? {
        let e = e.map_err(|e| Error::io("read", dir, e))?;
        let name = e.file_name();
        // fallback: entries of /proc that are not numbers are not processes
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let f = PathBuf::from(format!("/proc/{pid}/stat"));
        let Some(text) = fallback::gone(std::fs::read_to_string(&f), "process table", &f) else { continue };
        out.push(parse_stat(pid, &text)?);
    }
    Ok(out)
}

/// A `/proc/PID/stat` line. The command name sits in parentheses and may hold spaces and parentheses, so fields are counted
/// from the last `)`.
pub fn parse_stat(pid: i32, text: &str) -> Result<Proc> {
    let bad = || Error::Other(format!("bad /proc/{pid}/stat: {text:?}"));
    let rest = text.rsplit_once(')').ok_or_else(bad)?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| -> Result<u64> { f.get(i).ok_or_else(bad)?.parse().map_err(|_| bad()) };
    let ticks = rustix::param::clock_ticks_per_second();
    let cpu = num(11)? + num(12)? + num(13)? + num(14)?;
    Ok(Proc {
        pid,
        ppid: num(1)? as i32,
        state: f.first().and_then(|s| s.chars().next()).ok_or_else(bad)?,
        cpu_usec: cpu * 1_000_000 / ticks,
        rss: num(21)? * rustix::param::page_size() as u64,
        start: f.get(19).ok_or_else(bad)?.to_string(),
        sid: Some(f.get(3).ok_or_else(bad)?.parse().map_err(|_| bad())?), // -1 for a process that is ending
    })
}

/// `Pss_Anon` + `Pss_Shmem` of a `/proc/PID/smaps_rollup` text, in bytes.
pub fn parse_smaps_held(text: &str) -> Result<u64> {
    let mut n = 0;
    for key in ["Pss_Anon:", "Pss_Shmem:"] {
        let line = text.lines().find(|l| l.starts_with(key)).ok_or_else(|| Error::Other(format!("/proc smaps_rollup has no {key} (a Linux kernel of 4.14 or newer gives it)")))?;
        let kb: u64 = line[key.len()..].split_whitespace().next().ok_or_else(|| Error::Other(format!("bad status line {line:?}")))?.parse().map_err(|_| Error::Other(format!("bad status line {line:?}")))?;
        n += kb * 1024;
    }
    Ok(n)
}

#[cfg(target_os = "linux")]
fn name_os(pid: i32) -> Result<Option<String>> {
    let f = PathBuf::from(format!("/proc/{pid}/comm"));
    Ok(fallback::gone(std::fs::read_to_string(&f), "process name", &f).map(|t| t.trim_end().to_string()))
}

#[cfg(target_os = "linux")]
fn held_os(p: &Proc) -> Result<u64> {
    let f = PathBuf::from(format!("/proc/{}/smaps_rollup", p.pid));
    parse_smaps_held(&std::fs::read_to_string(&f).map_err(|e| Error::io("read", &f, e))?)
}

#[cfg(target_os = "linux")]
fn runnable_os(p: &Proc) -> Result<u64> {
    let task_dir = PathBuf::from(format!("/proc/{}/task", p.pid));
    let Some(tasks) = fallback::gone(std::fs::read_dir(&task_dir), "process thread list", &task_dir) else { return Ok(0) };
    let mut n = 0;
    for t in tasks {
        let Some(t) = fallback::gone(t, "process thread list", &task_dir) else { continue };
        let stat = PathBuf::from(format!("/proc/{}/task/{}/stat", p.pid, t.file_name().to_string_lossy()));
        let Some(st) = fallback::gone(std::fs::read(&stat), "thread state", &stat) else { continue };
        if let Some(i) = st.iter().rposition(|&b| b == b')') {
            if st.get(i + 2) == Some(&b'R') {
                n += 1;
            }
        }
    }
    Ok(n)
}

/// The kernel's `PF_EXITING` bit among the flags of `/proc/PID/stat`: set as a process starts to exit, and kept while it is a zombie.
const PF_EXITING: u64 = 0x4;

/// Whether the process has gone, or is exiting and has not been reaped yet.
fn exited(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // the flags are the seventh field after the last `)` of the name
        // fallback: a line with no flags to read does not say the process exited, so the refusal is told
        Ok(t) => t.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(6)?.parse::<u64>().ok()).is_some_and(|flags| flags & PF_EXITING != 0),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()),
    }
}

/// The text of `/proc/PID/io`. None when the process has gone or exited, quietly: the kernel answers "permission denied" for
/// an exited process nobody has reaped, so a refusal is told apart by `exited`. None also when a live process's counters
/// cannot be read, told on stderr.
pub(crate) fn io_text(pid: i32) -> Option<String> {
    let f = PathBuf::from(format!("/proc/{pid}/io"));
    match std::fs::read_to_string(&f) {
        // fallback: an exited process has no counters left to read, the same as one that has gone
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && exited(pid) => None,
        r => fallback::gone(r, "process io counters", &f),
    }
}

#[cfg(target_os = "linux")]
fn io_os(p: &Proc) -> Result<Option<(u64, u64)>> {
    let f = PathBuf::from(format!("/proc/{}/io", p.pid));
    let Some(t) = io_text(p.pid) else { return Ok(None) };
    let (mut r, mut w) = (0u64, 0u64);
    for line in t.lines() {
        if let Some((k, v)) = line.split_once(": ") {
            let n: u64 = v.trim().parse().map_err(|_| Error::Other(format!("{}: bad line {line:?}", f.display())))?;
            match k {
                "rchar" => r = n,
                "wchar" => w = n,
                _ => {}
            }
        }
    }
    Ok(Some((r, w)))
}

#[cfg(target_os = "linux")]
fn cmdline_os(pid: i32) -> Result<Option<Vec<String>>> {
    let f = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let Some(b) = fallback::gone(std::fs::read(&f), "process command line", &f) else { return Ok(None) };
    Ok(Some(b.split(|&c| c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect()))
}

// ---- macOS ----

/// `ps -axo pid=,ppid=,rss=,time=,state=,lstart=` output. The last column (start time) holds spaces, so it is the rest of the line.
pub fn parse_ps(text: &str) -> Result<Vec<Proc>> {
    let mut out = vec![];
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let bad = || Error::Other(format!("bad `ps` line {line:?}"));
        let mut it = line.split_whitespace();
        let pid: i32 = it.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        let ppid: i32 = it.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        let rss_kb: u64 = it.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        let cpu = parse_ps_time(it.next().ok_or_else(bad)?)?;
        let state = it.next().ok_or_else(bad)?.chars().next().ok_or_else(bad)?;
        let start = it.collect::<Vec<_>>().join("_");
        if start.is_empty() {
            return Err(bad());
        }
        out.push(Proc { pid, ppid, state, cpu_usec: cpu, rss: rss_kb * 1024, start, sid: None });
    }
    Ok(out)
}

/// `ps` CPU time `[[D-]HH:]MM:SS[.ss]` in microseconds.
pub fn parse_ps_time(t: &str) -> Result<u64> {
    let bad = || Error::Other(format!("bad `ps` CPU time {t:?}"));
    let (days, rest) = match t.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().map_err(|_| bad())?, r),
        None => (0, t),
    };
    let mut secs = 0.0f64;
    for part in rest.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().map_err(|_| bad())?;
    }
    Ok(((days * 86400) as f64 * 1e6 + secs * 1e6).round() as u64)
}

#[cfg(target_os = "macos")]
use super::proc;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
fn ps(args: &[&str]) -> Result<proc::Out> {
    proc::run(Command::new("/bin/ps").args(args), Some(Duration::from_secs(10)))
}

#[cfg(target_os = "macos")]
fn snapshot_os() -> Result<Vec<Proc>> {
    let o = ps(&["-axo", "pid=,ppid=,rss=,time=,state=,lstart="])?;
    if !o.succeeded() {
        return Err(Error::Other(format!("ps failed: {}", o.stderr.trim())));
    }
    // the `ps` that read the table is a child of this process and shows in it as running: it is not a process of any job
    Ok(parse_ps(&o.stdout)?.into_iter().filter(|p| u32::try_from(p.pid) != Ok(o.pid)).collect())
}

#[cfg(target_os = "macos")]
fn held_os(p: &Proc) -> Result<u64> {
    Ok(p.rss)
}

#[cfg(target_os = "macos")]
fn runnable_os(p: &Proc) -> Result<u64> {
    Ok(u64::from(p.state == 'R'))
}

#[cfg(target_os = "macos")]
fn io_os(_: &Proc) -> Result<Option<(u64, u64)>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn name_os(pid: i32) -> Result<Option<String>> {
    Ok(cmdline_os(pid)?.and_then(|a| a.into_iter().next()))
}

#[cfg(target_os = "macos")]
fn cmdline_os(pid: i32) -> Result<Option<Vec<String>>> {
    let o = ps(&["-o", "command=", "-p", &pid.to_string()])?;
    // `ps -p` exits 1 when the process is gone
    match o.code {
        Some(0) => Ok(Some(o.stdout.split_whitespace().map(str::to_string).collect())),
        Some(1) if o.stdout.trim().is_empty() => Ok(None),
        c => Err(Error::Other(format!("ps -p {pid}: exit {c:?}: {}", o.stderr.trim()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_io_counters_of_an_exited_process_are_gone_and_of_a_live_one_reported() {
        use crate::core::fallback::own;
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        // the kernel answers EACCES, not ENOENT, for the io counters of an exited process that nobody has reaped yet
        let t = std::time::Instant::now();
        while !std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().contains(") Z ") {
            assert!(t.elapsed().as_secs() < 30, "the child never ended");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read_to_string(format!("/proc/{pid}/io")).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        let before = own::count();
        assert_eq!(io_text(pid), None);
        assert_eq!(own::count(), before, "an exited process is gone, not a fallback");
        child.wait().unwrap();
        if rustix::process::getuid().is_root() {
            return; // root may read every process's counters: nothing is denied
        }
        // process 1 lives and is another user's: its refusal is still told (once per process)
        assert_eq!(io_text(1), None);
        assert!(own::count() > before, "a live process's refusal is reported");
    }

    #[test]
    fn stat_with_awkward_command_name() {
        // fields after the last `)`: state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime cutime cstime ...
        let t = "42 (a b) c) S 7 42 42 0 -1 4194560 100 0 0 0 150 50 30 20 20 0 1 0 987654 1000000 25 18446744073709551615";
        let p = parse_stat(42, t).unwrap();
        let tick = rustix::param::clock_ticks_per_second();
        assert_eq!((p.ppid, p.state, p.start.as_str(), p.sid), (7, 'S', "987654", Some(42)));
        assert_eq!(p.cpu_usec, (150 + 50 + 30 + 20) * 1_000_000 / tick);
        assert_eq!(p.rss, 25 * rustix::param::page_size() as u64);
        assert!(parse_stat(1, "garbage").is_err());
    }

    #[test]
    fn smaps_held_is_proportional_anon_plus_shmem() {
        // a child of a fork shares 400 MB copy-on-write with 4 siblings and the parent: its proportional share is 80 MB
        let t = "00400000-ffffffffff601000 ---p 00000000 00:00 0   [rollup]\nRss:\t 500000 kB\nPss:\t 90000 kB\nPss_Anon:\t   81920 kB\nPss_File:\t 5 kB\nPss_Shmem:\t 20 kB\nShared_Clean:\t 3 kB\n";
        assert_eq!(parse_smaps_held(t).unwrap(), (81920 + 20) * 1024);
        assert!(parse_smaps_held("Rss:\t 5 kB\nPss:\t 4 kB\n").unwrap_err().to_string().contains("Pss_Anon"));
    }

    #[test]
    fn ps_lines_and_times() {
        // the macOS `ps` format, parsed here on Linux
        let t = "  101     1  2048   0:01.50 Ss   Tue Dec 16 10:00:00 2026\n  102   101  4096 1-02:03:04 R+   Tue Dec 16 10:00:01 2026\n";
        let v = parse_ps(t).unwrap();
        assert_eq!((v[0].pid, v[0].ppid, v[0].rss, v[0].cpu_usec, v[0].state), (101, 1, 2048 * 1024, 1_500_000, 'S'));
        assert_eq!(v[0].start, "Tue_Dec_16_10:00:00_2026");
        assert_eq!(v[1].cpu_usec, (86400 + 2 * 3600 + 3 * 60 + 4) * 1_000_000);
        assert_eq!(v[1].state, 'R');
        assert!(parse_ps("1 2 x").is_err());
        assert_eq!(parse_ps_time("12:34").unwrap(), (12 * 60 + 34) * 1_000_000);
        assert!(parse_ps_time("a:b").is_err());
    }

    fn p(pid: i32, ppid: i32) -> Proc {
        Proc { pid, ppid, state: 'S', cpu_usec: 0, rss: 0, start: "0".into(), sid: None }
    }

    #[test]
    fn descendants_follow_parents_and_stop_at_cycles() {
        let all = [p(10, 1), p(11, 10), p(12, 11), p(13, 10), p(20, 1), p(21, 20)];
        let mut d = descendants(&all, 10);
        d.sort();
        assert_eq!(d, [11, 12, 13]);
        assert!(descendants(&all, 99).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_is_in_the_table_with_readings() {
        let all = snapshot().unwrap();
        let me = all.iter().find(|x| x.pid == std::process::id() as i32).expect("own pid in the table");
        assert!(me.rss > 0 && me.cpu_usec > 0);
        assert!(held(me).unwrap() > 0 && runnable(me).unwrap() >= 1);
        assert!(io(me).unwrap().is_some());
        assert!(!cmdline(me.pid).unwrap().unwrap()[0].is_empty());
        assert_eq!(runner_of(&all, 1).unwrap(), None, "init is no runner");
    }
}
