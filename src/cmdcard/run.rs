//! Running a tapped card: a deletion removes the listed files itself; anything else is the system's git with its arguments, no shell, in its
//! own process group, for at most ten minutes. It is not a managed job on purpose: `job again` would let an agent run it again without a tap.

use super::effect::Deletion;
use super::{rules, CardError, OUT_MAX};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

pub const LIMIT_S: f64 = 600.0;

pub struct Job {
    pub args: Vec<String>,
    pub dir: PathBuf,
    pub deletion: Option<Deletion>,
    /// Where its output goes while it runs.
    pub log: PathBuf,
    /// Held while it runs: a free lock on a running card means that its dashboard stopped.
    pub lock: crate::core::state::FileLock,
}

pub struct Ended {
    pub ok: bool,
    /// One sentence for the card and the session.
    pub result: String,
    /// The end of what it printed.
    pub out: String,
    /// Its exit code; 0 or 1 for a deletion the workstation did itself (all gone, or not all); None when a signal ended it or it never started.
    pub exit: Option<i32>,
    /// The first line of its output, at most 200 characters.
    pub first: String,
}

impl Ended {
    /// A command that never started.
    pub fn not_run(result: String) -> Ended {
        Ended { ok: false, result, out: String::new(), exit: None, first: String::new() }
    }
}

/// Where a card's whole output is kept once it ended, beside the file it was written to while it ran.
pub fn kept(log: &std::path::Path) -> PathBuf {
    log.with_extension("out")
}

/// The first line with text in it, cut for the card.
fn first_line(t: &str) -> String {
    // fallback: a run with no output has no first line
    t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().filter(|c| !rules::hidden_text(&c.to_string())).take(200).collect() // fallback: no output, no line
}

/// A size as the page writes it.
pub fn size(b: u64) -> String {
    let mb = b as f64 / 1_048_576.0;
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else if mb >= 1.0 { format!("{mb:.0} MB") } else { format!("{:.0} kB", b as f64 / 1024.0) }
}

/// "3 files", "1 empty folder", "2 files and 1 folder"; what there is none of is left out.
fn count(files: usize, folders: usize) -> String {
    let some = |n: usize, w: &str| (n > 0).then(|| format!("{n} {w}{}", if n == 1 { "" } else { "s" }));
    // fallback: what there is none of is left out of the sentence
    let parts: Vec<String> = [some(files, "file"), some(folders, "folder")].into_iter().flatten().collect();
    if parts.is_empty() { "nothing".into() } else { parts.join(" and ") }
}

fn tail(b: &[u8]) -> String {
    let t: Vec<char> = String::from_utf8_lossy(b).trim_end().chars().filter(|c| *c == '\n' || !rules::hidden_text(&c.to_string())).collect();
    t[t.len().saturating_sub(OUT_MAX)..].iter().collect()
}

/// The last part of a file, enough for [`OUT_MAX`] characters.
fn read_end(p: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(p)?;
    let n = f.metadata()?.len();
    f.seek(SeekFrom::Start(n.saturating_sub(4 * OUT_MAX as u64)))?;
    let mut b = vec![];
    f.read_to_end(&mut b)?;
    Ok(b)
}

/// Run it and wait. `limit_s` is [`LIMIT_S`] outside tests.
pub fn run(j: &Job, limit_s: f64) -> Result<Ended, CardError> {
    if let Some(d) = &j.deletion {
        use std::io::Write;
        // opened before anything goes: a deletion whose output cannot be kept does not start, so none is ever reported as not run
        let mut kept_file = std::fs::OpenOptions::new().write(true).create_new(true).open(kept(&j.log)).map_err(|e| CardError::new(500, format!("cannot write its output file, so nothing was deleted: {e}")))?;
        let (files, r) = (d.files().count(), d.remove());
        let folders = d.entries.len() - files;
        let freed = format!("{} deleted, {} freed", count(r.files, r.folders), size(r.bytes));
        let result = if r.problems.is_empty() { format!("{freed}.") } else { format!("{freed}, {} not deleted.", count(files - r.files, folders - r.folders)) };
        // the full output of a deletion: its result, what stayed and why, then every path that went
        let log = format!("{result}\n{}{}\n", r.problems.iter().map(|p| format!("not deleted: {p}\n")).collect::<String>(), r.gone.iter().map(|p| format!("deleted {}", p.display())).collect::<Vec<_>>().join("\n"));
        // fallback: the deletion is done; a list that cannot be written is said on the card, and the result stands
        let unlisted = kept_file.write_all(log.as_bytes()).err().map(|e| format!(" The list of what went could not be written: {e}.")).unwrap_or_default();
        let result = format!("{result}{unlisted}");
        let out: Vec<char> = r.problems.join("\n").chars().take(OUT_MAX).collect();
        return Ok(Ended { ok: r.problems.is_empty(), first: result.clone(), result, out: out.into_iter().collect(), exit: Some(i32::from(!r.problems.is_empty())) });
    }
    let bad = |what: &str, e: std::io::Error| CardError::new(500, format!("{what}: {e}"));
    // a file, not a pipe: a program it leaves in the background would hold a pipe open for ever
    let log = std::fs::File::create(&j.log).map_err(|e| bad("cannot write its output file", e))?;
    crate::core::testrun::git_push(&j.args, &j.dir).map_err(|e| CardError::new(500, e))?;
    let mut c = Command::new(rules::system("git")?);
    rules::clean(&mut c).args(&j.args).current_dir(&j.dir).process_group(0);
    c.stdout(log.try_clone().map_err(|e| bad("cannot write its output file", e))?).stderr(log);
    let mut child = c.spawn().map_err(|e| bad("it could not start", e))?;
    let t0 = Instant::now();
    let mut late = false;
    let st = loop {
        if let Some(st) = child.try_wait().map_err(|e| bad("cannot wait for it", e))? {
            break st;
        }
        if !late && t0.elapsed().as_secs_f64() > limit_s {
            late = true;
            // SAFETY: killpg only sends a signal to the process group made for this command
            unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // the output stays for as long as the card, which links to it, under its own name: no file is left that a run still writes to
    let out = tail(&read_end(&j.log).map_err(|e| bad("cannot read its output", e))?);
    let first = {
        let mut head = vec![0u8; 2000];
        let n = std::fs::File::open(&j.log).and_then(|mut f| f.read(&mut head)).map_err(|e| bad("cannot read its output", e))?;
        first_line(&String::from_utf8_lossy(&head[..n]))
    };
    std::fs::rename(&j.log, kept(&j.log)).map_err(|e| bad("cannot keep its output file", e))?;
    let end = if late {
        format!("Stopped after {:.0} minutes", limit_s / 60.0)
    } else if st.success() {
        "Done".to_string()
    } else {
        // fallback: no exit code means that a signal ended it
        st.code().map_or("Stopped by a signal".to_string(), |c| format!("Failed with exit code {c}"))
    };
    Ok(Ended { ok: st.success() && !late, result: format!("{end}."), out, exit: if late { None } else { st.code() }, first })
}
