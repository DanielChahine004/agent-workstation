//! Running a tapped card: the program itself with its arguments, no shell, in its own process group, for at most ten minutes. It is not a
//! managed job on purpose: `job again` would let an agent run it a second time without a tap.

use super::effect::Deletion;
use super::{rules, CardError, OUT_MAX};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

pub const LIMIT_S: f64 = 600.0;

pub struct Job {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub dir: PathBuf,
    pub deletion: Option<Deletion>,
    /// Where its output goes while it runs.
    pub log: PathBuf,
}

pub struct Ended {
    pub ok: bool,
    /// One sentence for the card and the session.
    pub result: String,
    /// The end of what it printed.
    pub out: String,
}

/// A size as the page writes it.
pub fn size(b: u64) -> String {
    let mb = b as f64 / 1_048_576.0;
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else if mb >= 1.0 { format!("{mb:.0} MB") } else { format!("{:.0} kB", b as f64 / 1024.0) }
}

fn count(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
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
    let bad = |what: &str, e: std::io::Error| CardError::new(500, format!("{what}: {e}"));
    // a file, not a pipe: a program it leaves in the background would hold a pipe open for ever
    let log = std::fs::File::create(&j.log).map_err(|e| bad("cannot write its output file", e))?;
    let mut c = Command::new(&j.program);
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
    let out = tail(&read_end(&j.log).map_err(|e| bad("cannot read its output", e))?);
    std::fs::remove_file(&j.log).map_err(|e| bad("cannot remove its output file", e))?;
    let end = if late {
        format!("Stopped after {:.0} minutes", limit_s / 60.0)
    } else if st.success() {
        "Done".to_string()
    } else {
        // fallback: no exit code means that a signal ended it
        st.code().map_or("Stopped by a signal".to_string(), |c| format!("Failed with exit code {c}"))
    };
    let Some(d) = &j.deletion else { return Ok(Ended { ok: st.success() && !late, result: format!("{end}."), out }) };
    let (all, left) = (d.files().count(), d.left());
    let ok = st.success() && !late && left == 0;
    let result = if ok { format!("{} deleted, {} freed.", count(all), size(d.bytes())) } else { format!("{end}: {} deleted, {} still there.", count(all - left), left) };
    Ok(Ended { ok, result, out })
}
