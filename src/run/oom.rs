//! Words for a memory kill: which limit was hit, the peak, the `--mem` to try (never above what admission allows), who else
//! held memory.

use super::cgroup;
use super::memcap::MemCap;
use super::memcheck::{HeldBytes, MemCeiling};
use super::platform;
use crate::core::{fallback, Result};
use crate::core::record::JobRecord;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The start of the runner's note for a memory kill (the writer and the failure classifier both use it).
pub const OOM_NOTE: &str = "killed: out of memory";

pub fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
}

/// `--mem` value for a job that peaked at `peak` bytes: 1.5 x peak rounded up to 0.5 GB, like `7.5G`.
pub fn mem_suggest(peak: u64) -> String {
    let half = (1.5 * peak as f64 / (1u64 << 30) as f64 * 2.0 - 1e-9).ceil() / 2.0;
    if half.fract() == 0.0 {
        format!("{}G", half as u64)
    } else {
        format!("{half}G")
    }
}

/// Which limit an out-of-memory kill hit, in words: the innermost cgroup whose own `oom` count rose since `before`.
/// None rose: the machine ran out. `jobs_slice` is the jobs slice's cgroup folder.
pub fn oom_limit(cg: &str, before: &HashMap<PathBuf, u64>, rec: &JobRecord, jobs_slice: &Path, jobs_cap_text: &str) -> String {
    // Walk from the job's cgroup upwards, innermost first.
    let own = cgroup::dir(cg);
    let now = cgroup::oom_events(cg);
    let mut p = own.clone();
    while p.starts_with(cgroup::ROOT) && p != Path::new(cgroup::ROOT) {
        if let Some(n) = now.get(&p) {
            // fallback: absent reading counts as 0, as Python
            if *n > before.get(&p).copied().unwrap_or(0) {
                if p == own {
                    // fallback: a record with no --mem text shows a question mark in this note
                    return format!("limit: --mem {}", rec.str("mem_limit").unwrap_or("?"));
                }
                if p == jobs_slice {
                    return format!("limit: the {jobs_cap_text} jobs cap");
                }
                let max_file = p.join("memory.max");
                let mx = match std::fs::read_to_string(&max_file) {
                    Ok(t) => t.trim().parse::<u64>().map(gb).unwrap_or_else(|_| t.trim().to_string()), // fallback: a non-number such as `max` is shown as written
                    Err(e) => {
                        fallback::used_once(&max_file.display().to_string(), "memory limit of a cgroup", format!("{}: {e}", max_file.display()), "?");
                        "?".to_string()
                    }
                };
                // fallback: only the cgroup root has no name, and it is never a limit; shown empty
                return format!("limit: {} cap {mx}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            }
        }
        match p.parent() {
            Some(q) => p = q.to_path_buf(),
            None => break,
        }
    }
    "the machine ran out of memory".into()
}

/// True if the jobs cap was hit (its own `oom` count rose since `before`) and the job's own limit was not.
pub fn oom_cap_hit(cg: &str, before: &HashMap<PathBuf, u64>, jobs_slice: &Path) -> bool {
    let now = cgroup::oom_events(cg);
    let own = cgroup::dir(cg);
    // fallback: absent reading counts as 0, as Python
    let rose = |p: &Path| now.get(p).copied().unwrap_or(0) > before.get(p).copied().unwrap_or(0);
    rose(jobs_slice) && !rose(&own)
}

/// The highest memory a job's cgroup held, page cache included (`memory.peak`); on the Posix back-end, the sampled held memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeakBytes(pub u64);

/// What is known of a killed job, for the words of its note. None: not known.
#[derive(Clone, Debug, Default)]
pub struct KillFacts {
    pub peak: Option<PeakBytes>,
    /// The largest memory without page cache the guard sampled.
    pub held: Option<HeldBytes>,
    /// The job's own `--mem`.
    pub limit: Option<MemCap>,
    /// The most a job can be admitted with here.
    pub ceiling: Option<MemCeiling>,
    /// The jobs cap was hit, not the job's own limit.
    pub cap_hit: bool,
}

/// The job's `--mem` text as a size. A text that is no size is logged and counted, then read as none.
pub fn own_limit(text: Option<&str>) -> Option<MemCap> {
    let s = text.filter(|s| !s.is_empty())?;
    match MemCap::parse(s) {
        Ok(m) => Some(m),
        Err(e) => {
            fallback::used_once(s, "--mem in a memory-kill note", e, "advice as for a job with no --mem");
            None
        }
    }
}

/// The most a job can be admitted with, from the jobs cap (as the back-end reads it) and the machine's memory. A reading that
/// fails is logged and counted and sets no limit; None: neither is known, and the advice is not clamped.
pub fn admissible(jobs_cap: Result<u64>) -> Option<MemCeiling> {
    // fallback: logged each time by fallback::used
    let cap = jobs_cap.unwrap_or_else(|e| {
        fallback::used("memory ceiling", e, "not clamped to the jobs cap");
        0
    });
    // fallback: logged each time by fallback::used
    let total = platform::mem_avail_total().map(|m| m.1).unwrap_or_else(|e| {
        fallback::used("memory ceiling", e, "not clamped to the machine's memory");
        0
    });
    MemCeiling::of(cap, total)
}

/// `bytes` as a `--mem` text that does not exceed it: down to 0.5 GB, under 1 GB to whole MB.
fn mem_within(bytes: u64) -> String {
    if bytes < 1 << 30 {
        return format!("{}M", bytes >> 20);
    }
    let halves = bytes >> 29;
    if halves.is_multiple_of(2) {
        format!("{}G", halves / 2)
    } else {
        format!("{}.5G", halves / 2)
    }
}

/// The `--mem` to advise for a job that needed `need`: [`mem_suggest`], never above `ceiling`.
pub fn suggest_within(need: u64, ceiling: Option<MemCeiling>) -> MemCap {
    let text = match ceiling {
        Some(MemCeiling(c)) if MemCap::parse(&mem_suggest(need)).expect("mem_suggest writes a --mem size").bytes() > c => mem_within(c),
        _ => mem_suggest(need),
    };
    MemCap::parse(&text).expect("a size of this module is a --mem size")
}

/// The peak and what to do about it: never a size the manager would refuse.
fn advice(peak: u64, facts: &KillFacts) -> String {
    let own = facts.limit.as_ref().map(MemCap::bytes);
    let size = |b: u64| MemCap::parse(&mem_suggest(b)).expect("mem_suggest writes a --mem size of at least 0.5G");
    // The held memory sizes the advice, unless its size is no more than the limit the job had: the samples then missed the top
    // (or, at a cap kill, say nothing of what the job was about to take), so the peak does.
    let (basis, held_words, from_held) = match facts.held {
        Some(HeldBytes(h)) if own.is_none_or(|l| size(h).bytes() > l) => (h, format!(" ({} held without page cache)", gb(h)), ", sized from the held memory"),
        Some(HeldBytes(h)) => (peak, format!(" (only {} held in the samples, so sized from the peak)", gb(h)), ""),
        None => (peak, String::new(), ""),
    };
    let head = format!("; peak {}", gb(peak));
    // never below the --mem the job asked for
    let want = match &facts.limit {
        Some(l) if l.bytes() > size(basis).bytes() => l.clone(),
        _ => size(basis),
    };
    match facts.ceiling {
        Some(MemCeiling(c)) if own.is_some_and(|l| l >= c) || basis >= c => format!("{head}; the limit is the machine's cap of {}, so no larger --mem helps", gb(c)),
        Some(MemCeiling(c)) if want.bytes() > c => {
            let reached = match &facts.limit {
                Some(l) if !facts.cap_hit && peak >= l.bytes() => format!(" reached the {} limit", l.text()),
                _ => String::new(),
            };
            format!("{head}{held_words}{reached}; the most a job can get here is {} (--mem {})", gb(c), mem_within(c))
        }
        _ => format!("{head}{held_words}; rerun with --mem {}{from_held}", want.text()),
    }
}

/// Text added to a memory-kill note: the peak, the `--mem` to try, and for a cap kill the two other jobs that held most.
pub fn oom_hint(facts: &KillFacts, others: &[(String, u64)]) -> String {
    let mut out = match facts.peak {
        Some(PeakBytes(p)) if p > 0 => advice(p, facts),
        _ => "; peak unreadable".to_string(),
    };
    if facts.cap_hit {
        out += "; the jobs cap was hit, not this job's own limit";
        if !others.is_empty() {
            let top: Vec<String> = others.iter().take(2).map(|(n, b)| format!("{n} {}", gb(*b))).collect();
            out += &format!("; most held at the end by other jobs: {}", top.join(", "));
        }
    }
    out
}

/// The note of a memory kill, as the runner writes it.
pub fn kill_note(kills: u64, limit: &str, hint: &str) -> String {
    format!("{OOM_NOTE}: the kernel killed {kills} process(es), then the rest of the job was stopped ({limit}){hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_rounds_up_to_half_gb() {
        // Python: half = ceil(1.5*peak/2**30*2 - 1e-9)/2; f"{half:g}G"
        assert_eq!(mem_suggest(1 << 30), "1.5G");
        assert_eq!(mem_suggest(2 << 30), "3G");
        assert_eq!(mem_suggest(5 << 30), "7.5G");
        assert_eq!(mem_suggest(100 << 20), "0.5G");
        assert_eq!(mem_suggest(3 << 29), "2.5G"); // 1.5 GB peak: 2.25 -> 2.5
    }

    #[test]
    fn gb_one_decimal() {
        assert_eq!(gb(3 << 29), "1.5 GB");
        assert_eq!(gb(12 << 30), "12.0 GB");
    }

    #[test]
    fn hint_words() {
        assert_eq!(oom_hint(&KillFacts::default(), &[]), "; peak unreadable");
        assert_eq!(oom_hint(&KillFacts { peak: Some(PeakBytes(1 << 30)), ..Default::default() }, &[]), "; peak 1.0 GB; rerun with --mem 1.5G");
        let h = oom_hint(&KillFacts { peak: Some(PeakBytes(2 << 30)), cap_hit: true, ..Default::default() }, &[("a".into(), 4 << 30), ("b".into(), 2 << 30), ("c".into(), 1 << 30)]);
        assert_eq!(
            h,
            "; peak 2.0 GB; rerun with --mem 3G; the jobs cap was hit, not this job's own limit; most held at the end by other jobs: a 4.0 GB, b 2.0 GB"
        );
    }

    const G: u64 = 1 << 30;

    fn facts(peak: u64, limit: Option<&str>, cap: u64) -> KillFacts {
        KillFacts { peak: Some(PeakBytes(peak)), limit: limit.map(|l| MemCap::parse(l).unwrap()), ceiling: Some(MemCeiling(cap)), ..Default::default() }
    }

    #[test]
    fn advice_is_clamped_to_the_cap_and_says_so() {
        // 1.5 x 10 GB = 15 GB, above the 12 GB cap
        assert_eq!(oom_hint(&facts(10 * G, Some("10G"), 12 * G), &[]), "; peak 10.0 GB reached the 10G limit; the most a job can get here is 12.0 GB (--mem 12G)");
        // the jobs cap was hit: the job's own limit was not reached
        let f = KillFacts { cap_hit: true, ..facts(9425580032, Some("11G"), 12 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 8.8 GB; the most a job can get here is 12.0 GB (--mem 12G); the jobs cap was hit, not this job's own limit");
        // no --mem, others held 4.2 GB under the same cap
        let f = KillFacts { cap_hit: true, ..facts(11071959040, None, 12 * G) };
        assert_eq!(
            oom_hint(&f, &[("run_tests.py".into(), 42 * G / 10)]),
            "; peak 10.3 GB; the most a job can get here is 12.0 GB (--mem 12G); the jobs cap was hit, not this job's own limit; most held at the end by other jobs: run_tests.py 4.2 GB"
        );
        // a cap that is no multiple of 0.5 GB: the size is rounded down, never above it (11.7 GB -> 11.5G)
        assert_eq!(oom_hint(&facts(10 * G, None, 117 * G / 10), &[]), "; peak 10.0 GB; the most a job can get here is 11.7 GB (--mem 11.5G)");
    }

    #[test]
    fn a_job_already_at_the_cap_gets_no_size() {
        let want = "; the limit is the machine's cap of 12.0 GB, so no larger --mem helps";
        assert_eq!(oom_hint(&facts(12 * G, Some("12G"), 12 * G), &[]), format!("; peak 12.0 GB{want}"));
        // no --mem, and the job alone came to the cap
        assert_eq!(oom_hint(&facts(12 * G, None, 12 * G), &[]), format!("; peak 12.0 GB{want}"));
    }

    #[test]
    fn a_small_job_and_an_unknown_cap_keep_the_old_words() {
        assert_eq!(oom_hint(&facts(G, Some("1G"), 12 * G), &[]), "; peak 1.0 GB; rerun with --mem 1.5G");
        let f = KillFacts { ceiling: None, ..facts(10 * G, Some("10G"), 0) };
        assert_eq!(oom_hint(&f, &[]), "; peak 10.0 GB; rerun with --mem 15G");
    }

    #[test]
    fn the_held_memory_sizes_the_advice_where_it_says_more_than_the_limit() {
        // 1.5 x 6 GB = 9 GB, above the 8 GB limit; the peak alone would give 12 GB
        let f = KillFacts { held: Some(HeldBytes(6 * G)), ..facts(8 * G, Some("8G"), 24 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 8.0 GB (6.0 GB held without page cache); rerun with --mem 9G, sized from the held memory");
        // the samples saw less than the limit the job was killed at: they missed the top, so the peak sizes it, and says why
        let f = KillFacts { held: Some(HeldBytes(2 * G)), ..facts(8 * G, Some("8G"), 24 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 8.0 GB (only 2.0 GB held in the samples, so sized from the peak); rerun with --mem 12G");
        // held and clamped: 1.5 x 9307852800 B = 13 GB
        let f = KillFacts { held: Some(HeldBytes(9307852800)), ..facts(10 * G, Some("10G"), 12 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 10.0 GB (8.7 GB held without page cache) reached the 10G limit; the most a job can get here is 12.0 GB (--mem 12G)");
    }

    #[test]
    fn a_cap_kill_never_advises_below_the_jobs_own_mem() {
        // --mem 10G, the last sample saw 0.5 GB, the job was at 9.5 GB when the jobs cap killed it: 1.5 x 9.5 GB is over the cap
        let f = KillFacts { held: Some(HeldBytes(G / 2)), cap_hit: true, ..facts(19 * G / 2, Some("10G"), 12 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 9.5 GB (only 0.5 GB held in the samples, so sized from the peak); the most a job can get here is 12.0 GB (--mem 12G); the jobs cap was hit, not this job's own limit");
        // 1.5 x 5 GB = 7.5 GB is under the 11G the job asked for
        let f = KillFacts { cap_hit: true, ..facts(5 * G, Some("11G"), 12 * G) };
        assert_eq!(oom_hint(&f, &[]), "; peak 5.0 GB; rerun with --mem 11G; the jobs cap was hit, not this job's own limit");
    }

    #[test]
    fn note_has_the_python_shape() {
        assert_eq!(
            kill_note(1, "limit: --mem 256M", "; peak 0.3 GB; rerun with --mem 0.5G"),
            "killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M); peak 0.3 GB; rerun with --mem 0.5G"
        );
    }
}
