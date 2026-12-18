//! Why a job failed, from the tail of its log (job.py:5500, `failure_reason`), and the log tail reader.

use regex::Regex;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

fn ansi() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"\x1b\[[0-9;?]*[A-Za-z]")
}

fn reason_pat() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(
        &R,
        r"(?i)RESOURCE_EXHAUSTED|Failed to allocate device memory|CUDA_ERROR\w*|out of memory|\bKilled\b|No such file or directory|command not found|ModuleNotFoundError|Permission denied|^\s*(?:error|fatal)\b\s*[:\]]",
    )
}

fn gpu_mem() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)RESOURCE_EXHAUSTED|Failed to allocate device memory|CUDA_ERROR_OUT_OF_MEMORY|CUDA out of memory|cudaErrorMemoryAllocation")
}

pub const HINT_GPU_MEM: &str =
    "the GPU ran out of memory: use a smaller batch or grid, or let JAX allocate on demand (XLA_PYTHON_CLIENT_PREALLOCATE=false)";
pub const HINT_ENV: &str = "the program or package is not in this environment: run it through the project's pixi env";

pub fn hint_ram(jobs_cap_text: &str) -> String {
    format!("the job used more RAM than the machine allows (managed jobs share a {jobs_cap_text} cap): use fewer workers or smaller chunks")
}

/// Python's `str.splitlines()`.
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = it.peek() {
                    it.next();
                    start = j + 1;
                }
            }
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `" ".join(s.split())`, cut to `n` characters with an ellipsis.
pub fn clip(s: &str, n: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= n {
        t
    } else {
        let cut: String = t.chars().take(n - 1).collect();
        format!("{}…", cut.trim_end())
    }
}

fn only_punct(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| !(c.is_alphanumeric()))
}

/// The last `n` lines of the last 256 KiB of a file. A missing file gives "" (the log may not exist yet); a file that exists
/// but cannot be read gives "" too, logged and counted as a fallback.
pub fn tail_text(path: &Path, n: usize) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let size = f.seek(SeekFrom::End(0))?;
        f.seek(SeekFrom::Start(size.saturating_sub(256 * 1024)))?;
        let mut b = Vec::new();
        f.read_to_end(&mut b)?;
        Ok(b)
    };
    match read() {
        Ok(b) => {
            let t = String::from_utf8_lossy(&b).into_owned();
            let lines = splitlines(&t);
            lines[lines.len().saturating_sub(n)..].join("\n")
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            crate::core::fallback::used("log tail", format!("{}: {e}", path.display()), "no text");
            String::new()
        }
    }
}

/// `(line, hint)` for a failed job: the most telling line of the log's last ~200 lines and, for known causes, a hint.
/// The last line of a Python traceback wins, unless a known-cause line follows it; else the last known-cause line; else the
/// last real line (no `###` notes, progress, blanks). `jobs_cap_text` words the RAM hint.
pub fn failure_reason(log_text: &str, n: usize, jobs_cap_text: &str) -> (String, Option<String>) {
    let raw = splitlines(log_text);
    let raw = &raw[raw.len().saturating_sub(200)..];
    let lines: Vec<String> = raw
        .iter()
        .map(|ln| {
            let t = ansi().replace_all(ln, "");
            // fallback: a log with no usable line gives an empty reason, as Python
            t.rsplit('\r').next().unwrap_or("").trim_end().to_string()
        })
        .collect();
    let real: Vec<&String> = lines
        .iter()
        .filter(|ln| !ln.trim().is_empty() && !ln.trim_start().starts_with("###") && !ln.trim_start().starts_with("PROGRESS") && !ln.contains("%|"))
        .collect();
    let tb = real.iter().rposition(|l| l.starts_with("Traceback (most recent"));
    let pat = real.iter().rposition(|l| reason_pat().is_match(l));
    let mut line: Option<String> = None;
    if let Some(tbi) = tb {
        if pat.is_none_or(|p| p < tbi) {
            line = real[tbi + 1..]
                .iter()
                .find(|x| {
                    !x.chars().next().is_some_and(char::is_whitespace)
                        && !x.starts_with("Traceback (most recent")
                        && !x.starts_with("During handling")
                        && !x.starts_with("The above exception")
                })
                .map(|x| x.trim().to_string());
        }
    }
    if line.is_none() {
        if let Some(p) = pat {
            line = Some(real[p].trim().to_string());
        }
    }
    let text = lines.join("\n");
    let footer_lines: Vec<&String> = lines.iter().filter(|x| x.starts_with("###") && x.contains(" failed (exit ")).collect();
    let footer = footer_lines.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
    if line.is_none() && footer.to_lowercase().contains("out of memory") {
        static R: OnceLock<Regex> = OnceLock::new();
        let r = re(&R, r"^.*? failed \(exit [^)]*\) after \S+\s*");
        // fallback: a log with no usable line gives an empty reason, as Python
        let last = splitlines(&footer).last().copied().unwrap_or("");
        line = Some(r.replace(last, "").into_owned());
    }
    // fallback: a log with no usable line gives an empty reason, as Python
    let line = line.unwrap_or_else(|| real.iter().rev().find(|x| !only_punct(x.trim())).map(|x| x.trim().to_string()).unwrap_or_default());
    static KILLED: OnceLock<Regex> = OnceLock::new();
    static EXIT9: OnceLock<Regex> = OnceLock::new();
    static OOM: OnceLock<Regex> = OnceLock::new();
    static ENV: OnceLock<Regex> = OnceLock::new();
    let hint = if gpu_mem().is_match(&text) {
        Some(HINT_GPU_MEM.to_string())
    } else if footer.to_lowercase().contains("out of memory")
        || (re(&KILLED, r"\bKilled\b").is_match(&text) && re(&EXIT9, r"\(exit (-9|137)\)").is_match(&footer))
        || re(&OOM, r"(?i)out of memory").is_match(&text)
    {
        Some(hint_ram(jobs_cap_text))
    } else if re(&ENV, r"ModuleNotFoundError|command not found").is_match(&text) {
        Some(HINT_ENV.to_string())
    } else {
        None
    };
    (clip(&line, n), hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: &str = "12.0 GB";

    #[test]
    fn traceback_last_line_wins() {
        let log = "### job x\nstep 1\nTraceback (most recent call last):\n  File \"a.py\", line 3, in <module>\n    f()\nValueError: bad value\n\n### 2026 failed (exit 1) after 3s\n";
        assert_eq!(failure_reason(log, 160, CAP), ("ValueError: bad value".to_string(), None));
    }

    #[test]
    fn known_cause_after_traceback_wins_and_hints() {
        let log = "Traceback (most recent call last):\n  File \"a.py\"\nImportError: x\nbash: foo: command not found\n";
        let (l, h) = failure_reason(log, 160, CAP);
        assert_eq!(l, "bash: foo: command not found");
        assert_eq!(h.as_deref(), Some(HINT_ENV));
    }

    #[test]
    fn oom_footer_and_hint() {
        let log = "work\n\n### 2026-12-17 10:00:00 failed (exit -9) after 4s  killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M); peak 0.3 GB; rerun with --mem 0.5G\n";
        let (l, h) = failure_reason(log, 160, CAP);
        assert!(l.starts_with("killed: out of memory"), "{l}");
        assert!(h.unwrap().contains("12.0 GB cap"));
    }

    #[test]
    fn gpu_memory_hint_first() {
        let (l, h) = failure_reason("RESOURCE_EXHAUSTED: Out of memory while trying to allocate\n", 160, CAP);
        assert!(l.starts_with("RESOURCE_EXHAUSTED"));
        assert_eq!(h.as_deref(), Some(HINT_GPU_MEM));
    }

    #[test]
    fn last_real_line_and_skips() {
        let log = "hello\n  10%|###   | 1/10\nPROGRESS 3/4\n### note\n---\nfinal words here\n\n";
        assert_eq!(failure_reason(log, 160, CAP).0, "final words here");
        assert_eq!(failure_reason("", 160, CAP), (String::new(), None));
    }

    #[test]
    fn clip_and_splitlines() {
        assert_eq!(clip("a   b\tc", 10), "a b c");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
        assert_eq!(splitlines("a\r\nb\rc\nd"), ["a", "b", "c", "d"]);
        assert_eq!(splitlines("a\n"), ["a"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
    }

    #[test]
    fn tail_reads_the_end_only() {
        let d = crate::core::testutil::scratch("tail");
        let p = d.join("l.log");
        std::fs::write(&p, (0..500).map(|i| format!("line{i}\n")).collect::<String>()).unwrap();
        assert_eq!(tail_text(&p, 2), "line498\nline499");
        assert_eq!(tail_text(&d.join("none"), 2), "");
    }

    #[test]
    fn same_answers_as_python() {
        // Expected values: job.py `failure_reason` (with jobs_cap_text() = "12.0 GB") run on these logs.
        let ram = Some(hint_ram(CAP));
        let env = Some(HINT_ENV.to_string());
        let clipped = format!("{}…", "a".repeat(159));
        let cases: Vec<(String, &str, Option<String>)> = vec![
            ("### job x\nstep 1\nTraceback (most recent call last):\n  File \"a.py\", line 3, in <module>\n    f()\nValueError: bad value\n\n### 2026 failed (exit 1) after 3s\n".into(), "ValueError: bad value", None),
            ("Traceback (most recent call last):\n  File \"a.py\"\nImportError: x\nbash: foo: command not found\n".into(), "bash: foo: command not found", env.clone()),
            ("work\r\nprogress 10%\rprogress 50%\n### 2026-12-17 10:00:00 failed (exit -9) after 4s  killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M)\n".into(), "killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M)", ram.clone()),
            ("\x1b[31merror: bad thing\x1b[0m\nmore\n".into(), "error: bad thing", None),
            ("ok\nKilled\n### 2026 failed (exit 137) after 3s\n".into(), "Killed", ram.clone()),
            ("ModuleNotFoundError: No module named 'numpy'\n".into(), "ModuleNotFoundError: No module named 'numpy'", env),
            ("Traceback (most recent call last):\n  File \"a\"\nKeyError: 'x'\n\nDuring handling of the above exception, another exception occurred:\n\nTraceback (most recent call last):\n  File \"b\"\nRuntimeError: second\n".into(), "RuntimeError: second", None),
            ("xla: RESOURCE_EXHAUSTED: Out of memory\n".into(), "xla: RESOURCE_EXHAUSTED: Out of memory", Some(HINT_GPU_MEM.to_string())),
            ("fatal: not a git repo\nsomething else\n".into(), "fatal: not a git repo", None),
            ("   \n---\n===\n".into(), "", None),
            (format!("{}\n", "a".repeat(300)), &clipped, None),
            ("last line without newline".into(), "last line without newline", None),
        ];
        for (log, line, hint) in cases {
            assert_eq!(failure_reason(&log, 160, CAP), (line.to_string(), hint), "{log:?}");
        }
    }
}
