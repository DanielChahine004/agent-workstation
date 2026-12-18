//! Words for a memory kill: which limit was hit, the peak, the `--mem` to try, who else held memory.

use super::cgroup;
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
                        crate::core::fallback::used_once(&max_file.display().to_string(), "memory limit of a cgroup", format!("{}: {e}", max_file.display()), "?");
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

/// Text added to a memory-kill note: the peak, the `--mem` to try, and for a cap kill the two other jobs that held most.
pub fn oom_hint(peak: Option<u64>, cap_hit: bool, others: &[(String, u64)]) -> String {
    let mut out = match peak {
        Some(p) if p > 0 => format!("; peak {}; rerun with --mem {}", gb(p), mem_suggest(p)),
        _ => "; peak unreadable".to_string(),
    };
    if cap_hit {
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
        assert_eq!(oom_hint(None, false, &[]), "; peak unreadable");
        assert_eq!(oom_hint(Some(1 << 30), false, &[]), "; peak 1.0 GB; rerun with --mem 1.5G");
        let h = oom_hint(Some(2 << 30), true, &[("a".into(), 4 << 30), ("b".into(), 2 << 30), ("c".into(), 1 << 30)]);
        assert_eq!(
            h,
            "; peak 2.0 GB; rerun with --mem 3G; the jobs cap was hit, not this job's own limit; most held at the end by other jobs: a 4.0 GB, b 2.0 GB"
        );
    }

    #[test]
    fn note_has_the_python_shape() {
        assert_eq!(
            kill_note(1, "limit: --mem 256M", "; peak 0.3 GB; rerun with --mem 0.5G"),
            "killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M); peak 0.3 GB; rerun with --mem 0.5G"
        );
    }
}
