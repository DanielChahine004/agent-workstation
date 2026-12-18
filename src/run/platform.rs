//! Machine-wide readings (Linux): boot id, CPU count, `/proc/meminfo`.

use crate::core::{Error, Result};
use std::collections::HashMap;
use std::path::Path;

fn read(p: &str) -> Result<String> {
    std::fs::read_to_string(p).map_err(|e| Error::io("read", Path::new(p), e))
}

/// This boot's id (changes after every reboot or `wsl --shutdown`).
pub fn boot_id() -> Result<String> {
    let t = read("/proc/sys/kernel/random/boot_id")?;
    let t = t.trim();
    if t.is_empty() {
        return Err(Error::Other("/proc/sys/kernel/random/boot_id is empty".into()));
    }
    Ok(t.to_string())
}

/// Number of online CPUs, as Python's `os.cpu_count()` (`sysconf(_SC_NPROCESSORS_ONLN)`): not reduced by a cgroup CPU quota or
/// an affinity mask, so a `job` started inside a job's unit counts the same as one started from a shell.
pub fn ncpu() -> Result<usize> {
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

/// Default threads of a job: `ncpu - reserve`, at least 1.
pub fn default_threads(reserve: u32) -> Result<u32> {
    Ok((ncpu()? as u32).saturating_sub(reserve).max(1))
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
pub fn mem_avail_total() -> Result<(u64, u64)> {
    let m = parse_meminfo(&read("/proc/meminfo")?)?;
    let get = |k: &str| m.get(k).copied().ok_or_else(|| Error::Other(format!("/proc/meminfo has no {k}")));
    Ok((get("MemAvailable")?, get("MemTotal")?))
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
        assert!(default_threads(0).unwrap() >= 1);
        assert_eq!(default_threads(10_000).unwrap(), 1);
    }
}
