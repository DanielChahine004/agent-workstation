//! Size texts, as Python's `parse_size` (job.py:381).

use super::{Error, Result};

/// Bytes in `20G`, `8m`, `1.5G`, `100` (K, M, G, T; 1024-based; no other suffix).
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_uppercase();
    let (num, unit) = match t.chars().last() {
        Some(c @ ('K' | 'M' | 'G' | 'T')) => (&t[..t.len() - 1], Some(c)),
        _ => (&t[..], None),
    };
    let ok = {
        // fallback: no point in the number means there is no fraction part
        let (int, frac) = num.split_once('.').map_or((num, None), |(a, b)| (a, Some(b)));
        !int.is_empty()
            && int.bytes().all(|b| b.is_ascii_digit())
            && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    if !ok {
        return Err(Error::Parse(format!("bad size {s:?}: use a number with an optional K, M, G or T")));
    }
    let n: f64 = num.parse().map_err(|_| Error::Parse(format!("bad size {s:?}")))?;
    let mult: f64 = match unit {
        None => 1.0,
        Some('K') => 1024.0,
        Some('M') => 1024.0 * 1024.0,
        Some('G') => 1024.0 * 1024.0 * 1024.0,
        Some(_) => 1024.0 * 1024.0 * 1024.0 * 1024.0,
    };
    Ok((n * mult) as u64)
}

/// Logical threads no job is handed, kept for the host that shares the cores (`host_reserve_threads`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostReserve(pub u32);

impl HostReserve {
    /// 4 under WSL's kernel (Windows shares the cores, and its link to Linux starves when jobs fill them), else none.
    pub fn default_for(osrelease: &str) -> HostReserve {
        HostReserve(if osrelease.to_ascii_lowercase().contains("microsoft") { 4 } else { 0 })
    }
}

/// A CPU quota, in percent of one CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuPct(pub u64);

/// The smallest memory limit a job can start under.
pub const JOB_MEM_MIN: u64 = 16 << 20;

/// Refuse a size typed with no unit: the number means bytes, so it is a forgotten unit.
fn no_unit(name: &str, s: &str, bytes: u64) -> Error {
    // the example keeps the number typed where it reads as GB or MB
    let example = match bytes {
        0 => "4G".to_string(),
        1..128 => format!("{s}G"),
        _ if bytes < JOB_MEM_MIN => format!("{s}M"),
        _ => "20G".to_string(),
    };
    Error::Parse(format!("{name} {s} is {s} bytes; write a unit, for example {name} {example}"))
}

fn has_unit(s: &str) -> bool {
    s.trim().to_ascii_uppercase().ends_with(['K', 'M', 'G', 'T'])
}

/// [`parse_size`] for the size a person set as `name` (`--disk`, `mem_cap`): with no unit the number is bytes, and under
/// [`JOB_MEM_MIN`] it is refused as a forgotten unit. Text that is no size gives [`parse_size`]'s error.
pub fn typed_size(name: &str, s: &str) -> Result<u64> {
    let n = parse_size(s)?;
    if n < JOB_MEM_MIN && !has_unit(s) {
        return Err(no_unit(name, s, n));
    }
    Ok(n)
}

/// A whole percentage, 1 to 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Percent(pub u8);

/// When a `--gpu` job counts as idle: under `under` busy over the last `after` (`gpu_idle_under_pct`, `gpu_idle_after`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuIdleRule {
    pub after: std::time::Duration,
    pub under: Percent,
}

/// The `disk_floor` setting in bytes; 0 turns the floor off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskFloor(u64);

impl DiskFloor {
    pub const DEFAULT: DiskFloor = DiskFloor(15 << 30);

    /// A size with a unit, or `0`.
    pub fn parse(s: &str) -> Result<DiskFloor> {
        let n = parse_size(s)?;
        if n != 0 && !has_unit(s) {
            return Err(no_unit("disk_floor", s, n));
        }
        Ok(DiskFloor(n))
    }

    pub fn bytes(self) -> u64 {
        self.0
    }
}

/// The `disk_warn` setting in bytes: under this much free the user is told once (`run::diskwarn`); 0 turns it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskWarn(u64);

impl DiskWarn {
    pub const DEFAULT: DiskWarn = DiskWarn(55 << 30);

    /// A size with a unit, or `0`.
    pub fn parse(s: &str) -> Result<DiskWarn> {
        let n = parse_size(s)?;
        if n != 0 && !has_unit(s) {
            return Err(no_unit("disk_warn", s, n));
        }
        Ok(DiskWarn(n))
    }

    pub fn bytes(self) -> u64 {
        self.0
    }
}

/// The file whose last write the dashboard shows the age of once it is old (`analytics_history`): another tool's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalyticsFile {
    /// Set by the user: its absence is a fault, said once.
    Configured(std::path::PathBuf),
    /// Not set: `analytics/history.jsonl` of the state folder, read only if it is there.
    Default(std::path::PathBuf),
}

/// How old the last write of the `analytics_history` file is before the dashboard says so (`analytics_history_stale_after`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleAfter(pub std::time::Duration);

impl StaleAfter {
    pub const DEFAULT: StaleAfter = StaleAfter(std::time::Duration::from_secs(26 * 3600));
}

/// A job's `--mem`, checked: a size of at least [`JOB_MEM_MIN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobMem(u64);

impl JobMem {
    /// Upper-case K, M, G or T only, no spaces (the text goes to the unit's `MemoryMax` as written). A number with no unit
    /// means bytes, so below the minimum it is refused as a forgotten unit.
    pub fn parse(s: &str) -> Result<JobMem> {
        let like = || Error::Parse("--mem like 8G".into());
        if s != s.trim().to_ascii_uppercase() {
            return Err(like());
        }
        let n = parse_size(s).map_err(|_| like())?;
        if n >= JOB_MEM_MIN {
            return Ok(JobMem(n));
        }
        if s.ends_with(['K', 'M', 'G', 'T']) {
            let mb = JOB_MEM_MIN >> 20;
            return Err(Error::Parse(format!("--mem {s} is below the {mb} MB a job needs to start; use at least --mem {mb}M")));
        }
        Err(no_unit("--mem", s, n))
    }

    pub fn bytes(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_reserve_is_4_under_wsl_and_0_elsewhere() {
        assert_eq!(HostReserve::default_for("6.18.58.1-microsoft-standard-WSL2"), HostReserve(4));
        assert_eq!(HostReserve::default_for("4.4.0-19041-Microsoft"), HostReserve(4));
        assert_eq!(HostReserve::default_for("6.8.0-51-generic"), HostReserve(0));
    }

    #[test]
    fn sizes_are_1024_based() {
        assert_eq!(parse_size("20G").unwrap(), 20 * 1024 * 1024 * 1024);
        assert_eq!(parse_size(" 8m ").unwrap(), 8 * 1024 * 1024);
        assert_eq!(parse_size("1.5K").unwrap(), 1536);
        assert_eq!(parse_size("100").unwrap(), 100);
        assert_eq!(parse_size("12G").unwrap(), 12_884_901_888);
    }

    #[test]
    fn a_bare_job_memory_number_is_refused_with_the_unit_advice() {
        for (s, hint) in [("4", "4G"), ("0", "4G"), ("512", "512M"), ("8000000", "8000000M")] {
            let e = JobMem::parse(s).expect_err(s).to_string();
            assert_eq!(e, format!("--mem {s} is {s} bytes; write a unit, for example --mem {hint}"));
        }
    }

    #[test]
    fn a_job_memory_under_16m_is_refused() {
        for s in ["100K", "15M", "0G", "0.01G"] {
            let e = JobMem::parse(s).expect_err(s).to_string();
            assert_eq!(e, format!("--mem {s} is below the 16 MB a job needs to start; use at least --mem 16M"));
        }
    }

    #[test]
    fn a_job_memory_of_16m_or_more_is_accepted() {
        // 1024-based, by hand: 16 * 2^20, 4 * 2^30
        assert_eq!(JobMem::parse("16M").unwrap().bytes(), 16_777_216);
        assert_eq!(JobMem::parse("4G").unwrap().bytes(), 4_294_967_296);
        assert_eq!(JobMem::parse("16777216").unwrap().bytes(), 16_777_216);
    }

    #[test]
    fn a_job_memory_that_is_not_a_size_is_refused() {
        for s in ["8GB", "8g", " 8G", "lots"] {
            assert_eq!(JobMem::parse(s).expect_err(s).to_string(), "--mem like 8G", "{s:?}");
        }
    }

    #[test]
    fn a_typed_size_without_a_unit_is_refused_under_16m() {
        assert_eq!(typed_size("--disk", "4").unwrap_err().to_string(), "--disk 4 is 4 bytes; write a unit, for example --disk 4G");
        assert_eq!(typed_size("--disk", "1K").unwrap(), 1024);
        assert_eq!(typed_size("--disk", "16777216").unwrap(), 16_777_216);
    }

    #[test]
    fn a_disk_floor_needs_a_unit_unless_it_is_0() {
        assert_eq!(DiskFloor::parse("0").unwrap().bytes(), 0);
        // 1024-based, by hand: 15 * 2^30
        assert_eq!(DiskFloor::parse("15G").unwrap().bytes(), 16_106_127_360);
        assert_eq!(DiskFloor::DEFAULT.bytes(), 16_106_127_360);
        assert_eq!(DiskFloor::parse("15").unwrap_err().to_string(), "disk_floor 15 is 15 bytes; write a unit, for example disk_floor 15G");
        assert!(DiskFloor::parse("16106127360").is_err() && DiskFloor::parse("lots").is_err());
    }

    #[test]
    fn bad_sizes_are_errors() {
        for s in ["", "G", "1.G", ".5G", "1X", "-1G", "1GB", "1 2"] {
            assert!(parse_size(s).is_err(), "{s:?}");
        }
    }
}

/// Python's `fmt_bytes` (job.py:13012): `512B`, `1K`, `3M`, `1.5G`, `2.0T`; None is `-`.
pub fn fmt_bytes(b: Option<f64>) -> String {
    let Some(mut b) = b else { return "-".into() };
    for unit in ["B", "K", "M", "G", "T"] {
        if b.abs() < 1024.0 || unit == "T" {
            return if matches!(unit, "B" | "K" | "M") { format!("{b:.0}{unit}") } else { format!("{b:.1}{unit}") };
        }
        b /= 1024.0;
    }
    unreachable!("the T unit always returns")
}

/// Python's `fmt_dur` (job.py:13021): `42s`, `3m05s`, `2h07m`; None is `-`.
pub fn fmt_dur(s: Option<f64>) -> String {
    let Some(s) = s else { return "-".into() };
    let s = s as i64; // int() truncates toward zero
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod fmt_tests {
    use super::*;

    #[test]
    fn bytes_and_durations_as_python() {
        // Values from running job.py's fmt_bytes / fmt_dur.
        assert_eq!(fmt_bytes(None), "-");
        assert_eq!(fmt_bytes(Some(0.0)), "0B");
        assert_eq!(fmt_bytes(Some(1023.0)), "1023B");
        assert_eq!(fmt_bytes(Some(1024.0)), "1K");
        assert_eq!(fmt_bytes(Some(1536.0)), "2K");
        assert_eq!(fmt_bytes(Some(5.0 * 1048576.0)), "5M");
        assert_eq!(fmt_bytes(Some(1.5 * 1073741824.0)), "1.5G");
        assert_eq!(fmt_bytes(Some(3.0 * 1099511627776.0)), "3.0T");
        assert_eq!(fmt_dur(None), "-");
        assert_eq!(fmt_dur(Some(0.9)), "0s");
        assert_eq!(fmt_dur(Some(59.9)), "59s");
        assert_eq!(fmt_dur(Some(65.0)), "1m05s");
        assert_eq!(fmt_dur(Some(3599.0)), "59m59s");
        assert_eq!(fmt_dur(Some(7620.0)), "2h07m");
    }
}
