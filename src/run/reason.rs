//! Why a job failed, from the tail of its log (job.py:5500, `failure_reason`), and the log tail reader.

use crate::core::exit_cause::{classify, ExitCause, Facts};
use crate::core::record::JobRecord;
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
        r"(?i)RESOURCE_EXHAUSTED|Failed to allocate device memory|CUDA_ERROR\w*|out of memory|\bKilled\b|No such file or directory|command not found|ModuleNotFoundError|Permission denied|^\s*(?:error|fatal)\b\s*[:\]]|^\s*setup broken\b",
    )
}

fn gpu_mem() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)RESOURCE_EXHAUSTED|Failed to allocate device memory|CUDA_ERROR_OUT_OF_MEMORY|CUDA out of memory|cudaErrorMemoryAllocation")
}

pub const NO_ERROR_LINE: &str = "no error line found";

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

/// The command texts of a record: what the job ran (`cmd`) and, for `--on`, what the user gave (`run_cmd`).
pub fn record_commands(rec: &JobRecord) -> Vec<&str> {
    [rec.str("cmd"), rec.str("run_cmd")].into_iter().flatten().collect() // fallback: a record holds `run_cmd` only for --on
}

/// Lines that report progress, not what happened.
fn progress(l: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    l.trim_start().starts_with("PROGRESS") || l.contains("%|") || re(&R, r"\bready \(\d+(\.\d+)?s\)").is_match(l)
}

/// Whether `line` is the text of the command (or prompt) the job was given: it is the command, holds it whole, or is one
/// of its lines (the log echoes a command of many lines). A command of one word is part of every message about it, so only
/// the word alone counts.
fn command_text(line: &str, cmds: &[&str]) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let l = norm(line);
    cmds.iter().any(|c| {
        let c = c.trim();
        !c.is_empty()
            && (l == norm(c) || (c.contains(char::is_whitespace) && line.contains(c)) || (c.contains('\n') && c.lines().any(|x| norm(x) == l)))
    })
}

/// Whether a line reads like an error report. A count of zero errors is none, and so is a test that passed.
fn error_like(line: &str) -> bool {
    static ZERO: OnceLock<Regex> = OnceLock::new();
    static WORDS: OnceLock<Regex> = OnceLock::new();
    if line.ends_with(" ... ok") {
        return false;
    }
    let t = re(&ZERO, r#"(?i)\b0 (failed|errors?)\b|(errors?|failed)"?\s*[:=]\s*(0\b|\[\])|\bno (\w+ )?errors?\b"#).replace_all(line, "");
    re(&WORDS, r"error|Error|ERROR|failed|FAILED|panicked|No such file|not found|exit status|Segmentation fault|core dumped|: refused: ").is_match(&t)
        || reason_pat().is_match(&t)
}

/// `(line, hint)` for a failed job: the last error-like line of the log's last ~200 lines (a Python traceback's last line
/// counts as one) and, for known causes, a hint. Notes (`###`), progress and the job's own command `cmds` never count;
fn tail_lines(log_text: &str) -> Vec<String> {
    let raw = splitlines(log_text);
    let raw = &raw[raw.len().saturating_sub(200)..];
    raw.iter()
        .map(|ln| {
            let t = ansi().replace_all(ln, "");
            // fallback: a line that is only carriage returns is empty
            t.rsplit('\r').next().unwrap_or("").trim_end().to_string()
        })
        .collect()
}

/// The lines the command printed: not the job's headings, progress or the command's own text.
fn output_lines<'a>(lines: &'a [String], cmds: &[&str]) -> Vec<&'a String> {
    lines
        .iter()
        .filter(|ln| !ln.trim().is_empty() && !ln.trim_start().starts_with("###") && !progress(ln) && !command_text(ln, cmds))
        .collect()
}

/// Whether the command's own output says that the GPU ran out of memory.
pub fn gpu_out_of_memory(log_text: &str, cmds: &[&str]) -> bool {
    output_lines(&tail_lines(log_text), cmds).iter().any(|l| gpu_mem().is_match(l))
}

/// with no such line the reason is `NO_ERROR_LINE`. `jobs_cap_text` words the RAM hint.
pub fn failure_reason(log_text: &str, n: usize, jobs_cap_text: &str, cmds: &[&str]) -> (String, Option<String>) {
    let lines = tail_lines(log_text);
    let real = output_lines(&lines, cmds);
    // the line that ends the last traceback: the first one after it that is not indented
    let raised = real.iter().rposition(|l| l.starts_with("Traceback (most recent")).and_then(|tbi| {
        real[tbi + 1..]
            .iter()
            .position(|x| {
                !x.chars().next().is_some_and(char::is_whitespace)
                    && !x.starts_with("Traceback (most recent")
                    && !x.starts_with("During handling")
                    && !x.starts_with("The above exception")
            })
            .map(|p| tbi + 1 + p)
    });
    let last = real.iter().rposition(|l| error_like(l)).max(raised);
    let known = raised.is_some() || real.iter().any(|l| reason_pat().is_match(l));
    let mut line: Option<String> = None;
    if known {
        line = last.map(|i| real[i].trim().to_string());
    }
    let text = lines.join("\n");
    let footer_lines: Vec<&String> = lines.iter().filter(|x| x.starts_with("###") && x.contains(" failed (exit ")).collect();
    let footer = footer_lines.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
    if line.is_none() && footer.to_lowercase().contains("out of memory") {
        static R: OnceLock<Regex> = OnceLock::new();
        let r = re(&R, r"^.*? failed \(exit [^)]*\) after \S+\s*");
        // fallback: an empty footer leaves an empty note
        let note = splitlines(&footer).last().copied().unwrap_or("");
        line = Some(r.replace(note, "").into_owned());
    }
    // fallback: a log with no error-like line says so, never a plain line
    let line = line.or_else(|| last.map(|i| real[i].trim().to_string())).unwrap_or_else(|| NO_ERROR_LINE.to_string());
    static KILLED: OnceLock<Regex> = OnceLock::new();
    static OOM: OnceLock<Regex> = OnceLock::new();
    static ENV: OnceLock<Regex> = OnceLock::new();
    let hint = if gpu_mem().is_match(&text) {
        Some(HINT_GPU_MEM.to_string())
    } else if footer.to_lowercase().contains("out of memory")
        || (re(&KILLED, r"\bKilled\b").is_match(&text) && footer_lines.iter().any(|l| killed_footer(l)))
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

/// Whether the job's last heading gives an exit that means SIGKILL, by the table.
fn killed_footer(line: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let code = re(&R, r"\(exit (-?\d+)\)").captures(line).and_then(|c| c[1].parse::<i64>().ok()); // fallback: a heading without a code names no kill
    // fallback: a heading without a code names no kill
    code.is_some_and(|c| classify(c, Facts::ran(false, false)) == ExitCause::Signal(9))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: &str = "12.0 GB";

    #[test]
    fn traceback_last_line_wins() {
        let log = "### job x\nstep 1\nTraceback (most recent call last):\n  File \"a.py\", line 3, in <module>\n    f()\nValueError: bad value\n\n### 2026 failed (exit 1) after 3s\n";
        assert_eq!(failure_reason(log, 160, CAP, &[]), ("ValueError: bad value".to_string(), None));
    }

    #[test]
    fn a_machine_limit_refusal_is_the_reason() {
        for why in [
            "job run --on: gpu_pick: refused: no free GPU (need 8192 MiB free and no other user's process); GPU 0: only 100 MiB free",
            "job run --on: node1: refused: 0.5 GB free on /home/u/work, under min_free_gb = 5 GB",
            "job run --on: local_scratch: refused: cannot make /tmp/u-job-x",
        ] {
            let log = format!("### job x\n{why}\n### 2026 failed (exit 3) after 1s\n");
            assert_eq!(failure_reason(&log, 160, CAP, &[]).0, why);
        }
    }

    #[test]
    fn known_cause_after_traceback_wins_and_hints() {
        let log = "Traceback (most recent call last):\n  File \"a.py\"\nImportError: x\nbash: foo: command not found\n";
        let (l, h) = failure_reason(log, 160, CAP, &[]);
        assert_eq!(l, "bash: foo: command not found");
        assert_eq!(h.as_deref(), Some(HINT_ENV));
    }

    #[test]
    fn oom_footer_and_hint() {
        let log = "work\n\n### 2026-12-17 10:00:00 failed (exit -9) after 4s  killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped (limit: --mem 256M); peak 0.3 GB; rerun with --mem 0.5G\n";
        let (l, h) = failure_reason(log, 160, CAP, &[]);
        assert!(l.starts_with("killed: out of memory"), "{l}");
        assert!(h.unwrap().contains("12.0 GB cap"));
    }

    #[test]
    fn gpu_memory_hint_first() {
        let (l, h) = failure_reason("RESOURCE_EXHAUSTED: Out of memory while trying to allocate\n", 160, CAP, &[]);
        assert!(l.starts_with("RESOURCE_EXHAUSTED"));
        assert_eq!(h.as_deref(), Some(HINT_GPU_MEM));
    }

    #[test]
    fn plain_lines_are_no_reason() {
        let log = "hello\n  10%|###   | 1/10\nPROGRESS 3/4\n### note\n---\nfinal words here\n\n";
        assert_eq!(failure_reason(log, 160, CAP, &[]).0, NO_ERROR_LINE, "a plain last line is no reason");
        assert_eq!(failure_reason("", 160, CAP, &[]), (NO_ERROR_LINE.to_string(), None));
    }

    #[test]
    fn the_last_error_like_line_wins() {
        for (log, want) in [
            ("x.c:1: error: a\nERROR b\nmake: *** [all] Error 2\nbye\n", "make: *** [all] Error 2"),
            ("thread 'main' panicked at src/a.rs:3:5:\ndetail\n", "thread 'main' panicked at src/a.rs:3:5:"),
            ("step FAILED\ndone\n", "step FAILED"),
            ("wrapper: exit status 3\nbye\n", "wrapper: exit status 3"),
            ("sh: 1: foo: not found\n", "sh: 1: foo: not found"),
            ("./r.sh: line 9: 12 Segmentation fault (core dumped) ./a\nbye\n", "./r.sh: line 9: 12 Segmentation fault (core dumped) ./a"),
            ("Traceback (most recent call last):\n  File \"a\"\nSystemExit: stop\nbye\n", "SystemExit: stop"),
            ("error: real\nPROGRESS 1/2 error 0.5\n 50%|## | error\nerror cache ready (6s)\n", "error: real"),
            ("error: real\ntest result: ok. 3 passed; 0 failed\n0 errors, errors: 0, no errors\n", "error: real"),
            ("error: real\n{\"js_errors\": [], \"failed\": 0}\ntest an_error_is_returned ... ok\n", "error: real"),
        ] {
            assert_eq!(failure_reason(log, 160, CAP, &[]).0, want, "{log:?}");
        }
    }

    #[test]
    fn the_command_and_prompt_text_never_count() {
        // a many-line command is echoed under `### $`, its further lines without the marks
        let cmd = "python3 -c '\nraise SystemExit(\"error: no input\")\n'";
        let log = format!("### $ {cmd}\n\n### 2026 failed (exit 1) after 1s\n");
        assert_eq!(failure_reason(&log, 160, CAP, &[cmd]).0, NO_ERROR_LINE);
        // a line holding the whole command
        assert_eq!(failure_reason("+ make test-errors now\n", 160, CAP, &["make test-errors now"]).0, NO_ERROR_LINE);
        // a one-word command is in every error it causes: only the word alone is its text
        assert_eq!(failure_reason("/x/all.sh: No such file or directory\n", 160, CAP, &["/x/all.sh"]).0, "/x/all.sh: No such file or directory");
        assert_eq!(failure_reason("/x/error.sh\n", 160, CAP, &["/x/error.sh"]).0, NO_ERROR_LINE);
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
        // Expected values: job.py `failure_reason` (with jobs_cap_text() = "12.0 GB") run on these logs, except where job.py took
        // the last plain line: that is now `NO_ERROR_LINE`.
        let ram = Some(hint_ram(CAP));
        let env = Some(HINT_ENV.to_string());
        let clipped = format!("error{}…", "a".repeat(154));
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
            ("   \n---\n===\n".into(), NO_ERROR_LINE, None),
            (format!("error{}\n", "a".repeat(300)), &clipped, None),
            ("last line without newline".into(), NO_ERROR_LINE, None),
        ];
        for (log, line, hint) in cases {
            assert_eq!(failure_reason(&log, 160, CAP, &[]), (line.to_string(), hint), "{log:?}");
        }
    }
}
