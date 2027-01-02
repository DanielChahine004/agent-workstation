//! `job _supervise -- PROGRAM ARGS...`: the posix back-end starts every add-on command under this small process, which owns everything the
//! command starts. On Linux it is a child subreaper (PR_SET_CHILD_SUBREAPER): a process the command starts and orphans, setsid or double forks
//! included, becomes this process's descendant, and the `/proc` tree shows it. The command runs in a process group of its own.
//! When this process gets SIGTERM (from `stop`, or from the kernel when the server dies: the server sets PR_SET_PDEATHSIG on it), or
//! when the command exits (by itself or not), or when the process named by `--watch` (the server) is gone, every descendant is sent SIGTERM and, after a grace period, SIGKILL. Nothing the command
//! started outlives it.

use std::collections::{HashMap, HashSet};
use std::os::unix::process::CommandExt;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_secs(3);

/// Parent of every process: from `/proc` on Linux.
#[cfg(target_os = "linux")]
fn parents() -> Result<HashMap<i32, i32>, String> {
    let mut parent: HashMap<i32, i32> = HashMap::new();
    // fallback: an entry of /proc that cannot be read (its process ended) is skipped; /proc itself must read
    for e in std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?.flatten() {
        // fallback: a /proc entry that is not a pid is skipped
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        // fallback: a process that ended while we looked has no stat: skipped
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        // "pid (comm) S ppid ...": comm may hold spaces and parentheses, so cut at the last `)`
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else { continue };
        // fallback: a stat line with no parent field is skipped (the process ended while read)
        if let Some(pp) = rest.split_whitespace().nth(1).and_then(|p| p.parse::<i32>().ok()) {
            parent.insert(pid, pp);
        }
    }
    Ok(parent)
}

/// Parent of every process: from the process table of the Posix back-end (`ps`) where there is no `/proc` (macOS).
#[cfg(not(target_os = "linux"))]
fn parents() -> Result<HashMap<i32, i32>, String> {
    let all = crate::run::ptable::snapshot().map_err(|e| e.to_string())?;
    Ok(all.iter().map(|p| (p.pid, p.ppid)).collect())
}

/// Every process below `me` in the process tree (children, and on Linux what orphans reparented to `me`).
fn descendants(me: i32) -> Result<Vec<i32>, String> {
    let parent = parents()?;
    let mut found: Vec<i32> = vec![];
    let mut seen: HashSet<i32> = HashSet::from([me]);
    let mut frontier = vec![me];
    while let Some(p) = frontier.pop() {
        for (&c, &pp) in &parent {
            if pp == p && seen.insert(c) {
                found.push(c);
                frontier.push(c);
            }
        }
    }
    Ok(found)
}

fn reap() {
    // SAFETY: waitpid on any child with WNOHANG only collects exit statuses of processes that are this process's children.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

/// SIGTERM every descendant, then SIGKILL what is left after `GRACE`; returns when none is left.
fn end_all(me: i32) -> Result<(), String> {
    let t0 = Instant::now();
    let mut killed = false;
    loop {
        reap();
        let d = descendants(me)?;
        if d.is_empty() {
            return Ok(());
        }
        let late = t0.elapsed() > GRACE;
        for p in d {
            // SAFETY: a signal to a process of this tree; a pid that ended meanwhile gives ESRCH, which is fine
            unsafe { libc::kill(p, if late { libc::SIGKILL } else { libc::SIGTERM }) };
        }
        if late {
            killed = true;
        }
        if killed && t0.elapsed() > GRACE * 3 {
            return Err("processes of the command would not end".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The start time of a process (field 22 of its stat), so a reused pid is not taken for the server.
#[cfg(target_os = "linux")]
fn start_time(pid: i32) -> Option<String> {
    // fallback: a process with no readable stat is gone: its start time is none
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(19).map(str::to_string)
}

/// The start time of a process (`ps -o lstart=`), so a reused pid is not taken for the server.
#[cfg(not(target_os = "linux"))]
fn start_time(pid: i32) -> Option<String> {
    // fallback: a process `ps` does not list (or a failed `ps`) is gone: its start time is none
    let out = std::process::Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !t.is_empty()).then_some(t)
}

pub fn main(argv: &[String]) -> ExitCode {
    // `--watch PID [--stdin-first] --` first: end everything when that process is gone. `--stdin-first`: the command's stdin is a
    // pipe from that process, so give the command GRACE to end at its end-of-input before any signal (a Windows program started
    // from WSL takes no signal of ours; a signal to its Linux side at once could keep the end of input from reaching it).
    let (watch, stdin_first, argv) = match argv {
        [w, pid, rest @ ..] if w == "--watch" => {
            let (stdin_first, rest) = match rest {
                [f, dd, rest @ ..] if f == "--stdin-first" && dd == "--" => (true, rest),
                [dd, rest @ ..] if dd == "--" => (false, rest),
                _ => {
                    eprintln!("job _supervise: --watch PID [--stdin-first] -- PROGRAM [ARGS...]");
                    return ExitCode::from(2);
                }
            };
            match pid.parse::<i32>() {
                Ok(p) => (Some(p), stdin_first, rest),
                Err(e) => {
                    eprintln!("job _supervise: --watch {pid}: {e}");
                    return ExitCode::from(2);
                }
            }
        }
        _ => (None, false, argv),
    };
    let Some((prog, rest)) = argv.split_first() else {
        eprintln!("job _supervise: usage: job _supervise PROGRAM [ARGS...]");
        return ExitCode::from(2);
    };
    // Linux only: macOS has no subreaper, so a process the command orphans is not found afterwards (the command's group is still killed)
    // SAFETY: prctl with these arguments only sets a flag of this process.
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        eprintln!("job _supervise: cannot become the subreaper: {}", std::io::Error::last_os_error());
        return ExitCode::from(1);
    }
    let me = i32::try_from(std::process::id()).expect("a pid fits an i32");
    let term = Arc::new(AtomicBool::new(false));
    let mut sigs = match signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("job _supervise: cannot install signal handlers: {e}");
            return ExitCode::from(1);
        }
    };
    let flag = Arc::clone(&term);
    std::thread::spawn(move || {
        for _ in sigs.forever() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    if let Some(w) = watch {
        let Some(born) = start_time(w) else {
            eprintln!("job _supervise: the server (pid {w}) is already gone");
            return ExitCode::from(1);
        };
        let flag = Arc::clone(&term);
        std::thread::spawn(move || {
            while start_time(w).as_deref() == Some(born.as_str()) {
                std::thread::sleep(Duration::from_millis(500));
            }
            if stdin_first {
                // the main loop leaves by itself if the command ends meanwhile
                std::thread::sleep(GRACE);
            }
            flag.store(true, Ordering::SeqCst);
        });
    }
    let found = match crate::core::testrun::program(prog) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("job _supervise: {e}");
            return ExitCode::from(127);
        }
    };
    let mut cmd = std::process::Command::new(found);
    cmd.args(rest).process_group(0);
    // the command dies with this supervisor even when it is killed (SIGKILL runs no clean-up): the command's own parent-death signal
    // SAFETY: the closure only calls prctl and getppid, which are async-signal-safe
    // Linux only: macOS has no parent-death signal, so the command ends only through the group kill of a live supervisor
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != me {
                return Err(std::io::Error::other("the supervisor ended while the command was starting"));
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("job _supervise: cannot start `{prog}`: {e}");
            return ExitCode::from(127);
        }
    };
    let mut asked = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                // fallback: a command that ended by a signal exits with 128 + the signal number, as a shell reports it
                break st.code().unwrap_or(128 + std::os::unix::process::ExitStatusExt::signal(&st).unwrap_or(0)) as u8;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("job _supervise: cannot wait for `{prog}`: {e}");
                break 1;
            }
        }
        if term.load(Ordering::SeqCst) && !asked {
            asked = true;
            // the command's own group first (it may handle SIGTERM and clean up), then the rest of the tree in `end_all`
            let pg = i32::try_from(child.id()).expect("a pid fits an i32");
            // SAFETY: killpg to the group this process made for the command
            unsafe { libc::killpg(pg, libc::SIGTERM) };
            break_after(&mut child, GRACE);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // a process that left the command's group but not the tree is found by `end_all`; one still in the group is killed here at once
    // (a fork-and-exit hopper can outrun the /proc sweep, not a kill of the whole group)
    let pg = i32::try_from(child.id()).expect("a pid fits an i32");
    // SAFETY: killpg to the group this process made for the command
    unsafe { libc::killpg(pg, libc::SIGKILL) };
    if let Err(e) = end_all(me) {
        eprintln!("job _supervise: {e}");
        return ExitCode::from(1);
    }
    ExitCode::from(code)
}

/// Wait up to `grace` for the command to end after SIGTERM; kill its group if it does not.
fn break_after(child: &mut std::process::Child, grace: Duration) {
    let t0 = Instant::now();
    while t0.elapsed() < grace {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let pg = i32::try_from(child.id()).expect("a pid fits an i32");
    // SAFETY: as above
    unsafe { libc::killpg(pg, libc::SIGKILL) };
}
