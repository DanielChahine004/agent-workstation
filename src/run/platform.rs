//! Machine-wide readings: boot id, CPU count, memory (`/proc` on Linux; `sysctl` and `vm_stat` on macOS).

use crate::core::config::real_env;
use crate::core::units::{CpuPct, HostReserve};
use crate::core::{fallback, Error, Result};
use std::collections::HashMap;

#[cfg(target_os = "linux")]
fn read(p: &str) -> Result<String> {
    std::fs::read_to_string(p).map_err(|e| Error::io("read", std::path::Path::new(p), e))
}

/// This boot's id (changes after every reboot or `wsl --shutdown`).
#[cfg(target_os = "linux")]
pub fn boot_id() -> Result<String> {
    let t = read("/proc/sys/kernel/random/boot_id")?;
    let t = t.trim();
    if t.is_empty() {
        return Err(Error::Other("/proc/sys/kernel/random/boot_id is empty".into()));
    }
    Ok(t.to_string())
}

/// Tests only: the number of CPUs of the machine a test states. A release build never reads it.
pub const NCPU_ENV: &str = "JOBRS_TEST_NCPU";

fn stated_ncpu(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<usize>> {
    let Some(s) = env(NCPU_ENV) else { return Ok(None) };
    match s.parse::<usize>() {
        Ok(n) if n > 0 => Ok(Some(n)),
        _ => Err(Error::Config(format!("{NCPU_ENV}={s:?}: not a number of CPUs (1 or more)"))),
    }
}

/// CPUs this machine has: the online ones, or in a debug build the number [`NCPU_ENV`] states.
pub fn ncpu() -> Result<usize> {
    if cfg!(debug_assertions) {
        if let Some(n) = stated_ncpu(&real_env)? {
            return Ok(n);
        }
    }
    online_cpus()
}

/// Number of online CPUs, as Python's `os.cpu_count()` (`sysconf(_SC_NPROCESSORS_ONLN)`): not reduced by a cgroup CPU quota or
/// an affinity mask, so a `job` started inside a job's unit counts the same as one started from a shell.
#[cfg(target_os = "linux")]
fn online_cpus() -> Result<usize> {
    let p = "/sys/devices/system/cpu/online";
    parse_cpu_list(&read(p)?).ok_or_else(|| Error::Other(format!("{p}: cannot read the list of online CPUs")))
}

/// `0-3,5,7-8` -> 7. None for an empty or malformed list.
pub fn parse_cpu_list(text: &str) -> Option<usize> {
    let mut n = 0;
    for part in text.trim().split(',') {
        n += match part.split_once('-') {
            Some((a, b)) => {
                // fallback: a CPU list that does not parse is rejected by the None result; the caller reports it
                let (a, b): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
                b.checked_sub(a)? + 1
            }
            None => {
                // fallback: a CPU list that does not parse is rejected by the None result; the caller reports it
                part.parse::<usize>().ok()?;
                1
            }
        };
    }
    (n > 0).then_some(n)
}

/// The threads a job is sized from: `ncpu` less the larger of `reserve_threads` and the host reserve, at least 1.
pub fn thread_budget(ncpu: u32, reserve: u32, host: HostReserve) -> u32 {
    ncpu.saturating_sub(reserve.max(host.0)).max(1)
}

/// The `CPUQuota` of the jobs slice, in percent of one CPU: the threads jobs are sized from. `job install` writes it and
/// `job top` checks the running slice against it.
pub fn jobs_quota_pct(threads: u32) -> u64 {
    u64::from(threads) * 100
}

/// Why the quota of the jobs slice `slice` and the thread budget disagree, and what to do; None when they agree.
pub fn quota_mismatch(slice: &str, quota: CpuPct, ncpu: u32, reserve: u32, host: HostReserve) -> Option<String> {
    let threads = thread_budget(ncpu, reserve, host);
    let (CpuPct(allows), want) = (quota, jobs_quota_pct(threads));
    let (word, fix) = match allows.cmp(&want) {
        std::cmp::Ordering::Equal => return None,
        std::cmp::Ordering::Greater => ("more", format!("the threads to stay free are not protected: set CPUQuota={want}% in {slice}, then `systemctl --user daemon-reload`")),
        std::cmp::Ordering::Less => (
            "less",
            format!("jobs get more threads than the slice can run: to keep that quota set host_reserve_threads = {} in config.toml; to drop it set CPUQuota={want}% in {slice}, then `systemctl --user daemon-reload`", u64::from(ncpu).saturating_sub(allows / 100)),
        ),
    };
    Some(format!("{slice} allows {allows}% CPU, {word} than the {want}% jobs are sized for ({threads} threads); {fix}"))
}

/// [`thread_budget`], naming the clamp: a reserve that leaves no thread of the machine gives 1, a fallback logged and counted
/// (once per process for each reserve and machine size).
pub fn budget_with_fallback(ncpu: u32, reserve: u32, host: HostReserve) -> u32 {
    let kept = reserve.max(host.0);
    if kept > 0 && kept >= ncpu {
        // fallback: the reserve leaves nothing to hand out: a job still gets one thread
        fallback::used_once(&format!("{kept}/{ncpu}"), "thread reserve not below the CPU count", format!("{kept} threads are to stay free, the machine has {ncpu}"), "1 thread for jobs");
    }
    thread_budget(ncpu, reserve, host)
}

/// [`thread_budget`] of this machine, for what sizes no job (help text, a note, a ceiling): a clamp is not reported there.
pub fn budget_here(reserve: u32, host: HostReserve) -> Result<u32> {
    Ok(thread_budget(ncpu()? as u32, reserve, host))
}

/// Default threads of a job about to be made on this machine ([`budget_with_fallback`]).
pub fn default_threads(reserve: u32, host: HostReserve) -> Result<u32> {
    Ok(budget_with_fallback(ncpu()? as u32, reserve, host))
}

/// The most threads a job here may ask for; None when nothing is kept for the host (any `--threads` is then taken).
pub fn thread_ceiling(host: HostReserve) -> Result<Option<u32>> {
    Ok(match host.0 {
        0 => None,
        _ => Some(budget_here(0, host)?),
    })
}

/// A local job's `asked` threads lowered to [`thread_ceiling`], so that a script asking for the whole machine still runs: a named
/// fallback, logged and counted. None when `asked` is within the ceiling.
pub fn lowered_for_host(asked: u64, host: HostReserve) -> Result<Option<u32>> {
    let Some(max) = thread_ceiling(host)?.filter(|max| asked > u64::from(*max)) else { return Ok(None) };
    // fallback: more threads asked for than may be handed out: the job gets the ceiling
    fallback::used("threads over the host reserve", format!("{asked} threads asked, {} kept for the host", host.0), &format!("{max} threads"));
    Ok(Some(max))
}

/// Parse `/proc/meminfo` text into name -> bytes.
pub fn parse_meminfo(text: &str) -> Result<HashMap<String, u64>> {
    let mut m = HashMap::new();
    for line in text.lines() {
        let (k, rest) = line.split_once(':').ok_or_else(|| Error::Other(format!("bad /proc/meminfo line {line:?}")))?;
        let bad = || Error::Other(format!("bad /proc/meminfo line {line:?}"));
        let n: u64 = rest.split_whitespace().next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        m.insert(k.to_string(), n * 1024);
    }
    Ok(m)
}

/// `(MemAvailable, MemTotal)` in bytes.
#[cfg(target_os = "linux")]
pub fn mem_avail_total() -> Result<(u64, u64)> {
    let m = parse_meminfo(&read("/proc/meminfo")?)?;
    let get = |k: &str| m.get(k).copied().ok_or_else(|| Error::Other(format!("/proc/meminfo has no {k}")));
    Ok((get("MemAvailable")?, get("MemTotal")?))
}

/// A `sysctl` value of text type by name.
#[cfg(not(target_os = "linux"))]
fn sysctl_text(name: &str) -> Result<String> {
    let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", name]).output().map_err(|e| Error::Other(format!("cannot run sysctl -n {name}: {e}")))?;
    if !out.status.success() {
        return Err(Error::Other(format!("sysctl -n {name} failed: {}", out.status)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// This boot's id (`kern.bootsessionuuid`; changes after every reboot).
#[cfg(not(target_os = "linux"))]
pub fn boot_id() -> Result<String> {
    let t = sysctl_text("kern.bootsessionuuid")?;
    if t.is_empty() {
        return Err(Error::Other("sysctl kern.bootsessionuuid is empty".into()));
    }
    Ok(t)
}

/// Number of online CPUs (`sysconf(_SC_NPROCESSORS_ONLN)`).
#[cfg(not(target_os = "linux"))]
fn online_cpus() -> Result<usize> {
    // SAFETY: sysconf with a valid name only reads a system constant
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    match usize::try_from(n) {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(Error::Other(format!("sysconf(_SC_NPROCESSORS_ONLN) gave {n}"))),
    }
}

/// `(available, total)` memory in bytes: `hw.memsize`, and free + inactive + speculative + purgeable pages of `vm_stat`.
#[cfg(not(target_os = "linux"))]
pub fn mem_avail_total() -> Result<(u64, u64)> {
    let total: u64 = sysctl_text("hw.memsize")?.parse().map_err(|e| Error::Other(format!("sysctl hw.memsize is not a number: {e}")))?;
    let out = std::process::Command::new("/usr/bin/vm_stat").output().map_err(|e| Error::Other(format!("cannot run vm_stat: {e}")))?;
    if !out.status.success() {
        return Err(Error::Other(format!("vm_stat failed: {}", out.status)));
    }
    Ok((parse_vm_stat(&String::from_utf8_lossy(&out.stdout))?, total))
}

/// `(total, free)` swap in bytes from `sysctl vm.swapusage` (`total = 2048.00M  used = 1.00M  free = 2047.00M  (encrypted)`).
#[cfg(not(target_os = "linux"))]
pub fn swap_total_free() -> Result<(u64, u64)> {
    parse_swapusage(&sysctl_text("vm.swapusage")?)
}

/// The total and free figures of a `vm.swapusage` text, in bytes.
#[cfg(not(target_os = "linux"))]
pub fn parse_swapusage(text: &str) -> Result<(u64, u64)> {
    let figure = |key: &str| -> Result<u64> {
        let bad = |why: String| Error::Other(format!("vm.swapusage {text:?}: {why}"));
        let rest = text.split(&format!("{key} = ")).nth(1).ok_or_else(|| bad(format!("no `{key} =`")))?;
        let word = rest.split_whitespace().next().ok_or_else(|| bad(format!("nothing after `{key} =`")))?;
        let (num, unit) = word.split_at(word.len() - 1);
        let mult = match unit {
            "K" => 1024.0,
            "M" => 1024.0 * 1024.0,
            "G" => 1024.0 * 1024.0 * 1024.0,
            other => return Err(bad(format!("unit {other:?}"))),
        };
        let n: f64 = num.parse().map_err(|e| bad(format!("{num:?}: {e}")))?;
        Ok((n * mult) as u64)
    };
    Ok((figure("total")?, figure("free")?))
}

/// Bytes available from `vm_stat` text: the pages that are free, inactive, speculative or purgeable, times the page size in its first line.
#[cfg(not(target_os = "linux"))]
pub fn parse_vm_stat(text: &str) -> Result<u64> {
    let bad = |what: &str| Error::Other(format!("vm_stat: {what}"));
    let first = text.lines().next().ok_or_else(|| bad("no output"))?;
    let word = first.split("page size of ").nth(1).and_then(|r| r.split_whitespace().next()).ok_or_else(|| bad(&format!("no page size in {first:?}")))?;
    let page: u64 = word.parse().map_err(|e| bad(&format!("page size {word:?}: {e}")))?;
    let mut pages = 0u64;
    for key in ["Pages free", "Pages inactive", "Pages speculative", "Pages purgeable"] {
        let line = text.lines().find(|l| l.starts_with(key)).ok_or_else(|| bad(&format!("no line {key:?}")))?;
        let v = line.split(':').nth(1).map(|v| v.trim().trim_end_matches('.')).ok_or_else(|| bad(&format!("no colon in {line:?}")))?;
        let n: u64 = v.parse().map_err(|e| bad(&format!("{line:?}: {e}")))?;
        pages += n;
    }
    Ok(pages * page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_is_in_bytes() {
        let m = parse_meminfo("MemTotal:       16384 kB\nMemAvailable:    1024 kB\nHugePages_Total:       0\n").unwrap();
        assert_eq!((m["MemTotal"], m["MemAvailable"], m["HugePages_Total"]), (16384 * 1024, 1024 * 1024, 0));
        assert!(parse_meminfo("garbage").is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn vm_stat_text_gives_available_bytes() {
        let t = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:                               10.\nPages active:                            999.\nPages inactive:                           20.\nPages speculative:                         3.\nPages purgeable:                           7.\n";
        assert_eq!(parse_vm_stat(t).unwrap(), (10 + 20 + 3 + 7) * 16384);
        assert!(parse_vm_stat("Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free: 1.\n").is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn swapusage_text_gives_total_and_free() {
        let (t, f) = parse_swapusage("total = 2048.00M  used = 1114.25M  free = 933.75M  (encrypted)").unwrap();
        assert_eq!((t, f), (2048 * 1024 * 1024, (933.75 * 1024.0 * 1024.0) as u64));
        assert!(parse_swapusage("total = 1X free = 1M").is_err());
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(parse_cpu_list("0-23\n"), Some(24));
        assert_eq!(parse_cpu_list("0-3,5,7-8"), Some(7));
        assert_eq!(parse_cpu_list("0"), Some(1));
        for bad in ["", "a", "3-1", "0-"] {
            assert_eq!(parse_cpu_list(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn threads_leave_the_reserve() {
        assert!(default_threads(0, HostReserve(0)).unwrap() >= 1);
        assert_eq!(default_threads(10_000, HostReserve(0)).unwrap(), 1);
    }

    #[test]
    fn a_stated_cpu_count_is_a_positive_number_or_an_error() {
        let env = |v: &'static str| move |k: &str| (k == NCPU_ENV).then(|| v.to_string());
        assert_eq!(stated_ncpu(&|_| None).unwrap(), None);
        assert_eq!(stated_ncpu(&env("16")).unwrap(), Some(16));
        for bad in ["", "0", "-1", "four"] {
            assert!(stated_ncpu(&env(bad)).unwrap_err().to_string().contains(NCPU_ENV), "{bad:?}");
        }
    }

    #[test]
    fn the_budget_keeps_the_larger_of_the_two_reserves() {
        assert_eq!(thread_budget(24, 2, HostReserve(0)), 22);
        assert_eq!(thread_budget(24, 2, HostReserve(4)), 20);
        assert_eq!(thread_budget(24, 6, HostReserve(4)), 18);
        assert_eq!(thread_budget(3, 2, HostReserve(4)), 1);
    }
}
