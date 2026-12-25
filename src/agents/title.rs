//! The title a session's transcript holds. A rename appends a `custom-title` record there, whichever process renamed the session;
//! the desktop app's file and another process's registry entry can keep the old title.

use super::project::Places;
use crate::core::fallback;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long the list of transcript files is kept before a session missing from it makes it be read again, or before it is re-read
/// so that a transcript that moved to another project folder is followed.
const INDEX_KEEP: Duration = Duration::from_secs(30);
const CHUNK: u64 = 1 << 20;

/// Whether a title is that of a retired or replaced session: it starts with "Old - " (a replaced session is
/// titled "Old - NAME - YYYY-MM-DD") or "OLD · ", or ends in "(retired DATE)" or "(old)".
pub fn is_retired(title: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^OLD · |^(?i:old - )|(?i:\((retired\b[^()]*|old)\)(\s*\((wsl|windows)\))?\s*$)").expect("fixed pattern")).is_match(title)
}

/// The title of one complete transcript line, if it is a rename record.
fn title_line(ln: &[u8]) -> Option<String> {
    if !ln.starts_with(b"{\"type\":\"custom-title\"") {
        return None;
    }
    let d: Value = serde_json::from_slice(ln).ok()?; // fallback: a transcript line that is not JSON is skipped
    d["customTitle"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from)
}

/// The newest title among the complete lines of `[from, size)`, read backwards so that a recent record costs one chunk however long
/// the file is, and the offset after the last complete line.
fn newest(path: &Path, from: u64, size: u64) -> std::io::Result<(Option<String>, u64)> {
    let mut f = File::open(path)?;
    let (mut hi, mut done) = (size, None);
    // the start of the lines already read: the end of a line that began before the chunk
    let mut carry: Vec<u8> = vec![];
    while hi > from {
        let lo = hi.saturating_sub(CHUNK).max(from);
        let mut buf = vec![0u8; (hi - lo) as usize];
        f.seek(SeekFrom::Start(lo))?;
        f.read_exact(&mut buf)?;
        buf.append(&mut carry);
        hi = lo;
        if done.is_none() {
            // what follows the last newline is still being written
            let Some(end) = buf.iter().rposition(|c| *c == b'\n') else { continue };
            done = Some(lo + end as u64 + 1);
            buf.truncate(end);
        }
        let mut lines = buf.split(|c| *c == b'\n');
        let first = if lo > from { lines.next() } else { None };
        if let Some(t) = lines.rev().find_map(title_line) {
            return Ok((Some(t), done.expect("set above")));
        }
        carry = first.map_or_else(Vec::new, <[u8]>::to_vec); // fallback: the chunk that starts the range carries no partial line
    }
    Ok((None, done.unwrap_or(from))) // fallback: no complete line in the range: it is read again when the file has grown
}

#[derive(Default)]
struct Read1 {
    size: u64,
    off: u64,
    title: Option<String>,
}

#[derive(Default)]
pub struct Titles {
    index: HashMap<String, PathBuf>,
    listed: Option<Instant>,
    read: HashMap<PathBuf, Read1>,
}

impl Titles {
    /// Every session's transcript: `<home>/projects/<folder>/<session id>.jsonl`; of two, the one written last.
    fn list(places: &Places) -> HashMap<String, PathBuf> {
        let mtime = |p: &Path| p.metadata().and_then(|m| m.modified()).ok(); // fallback: a file with no time loses to one with a time
        let mut out: HashMap<String, PathBuf> = HashMap::new();
        for (_, home) in places.session_homes() {
            let root = home.join("projects");
            let folders = match std::fs::read_dir(&root) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // fallback: a home with no projects folder has no transcripts
                Err(e) => {
                    fallback::used_once(&root.display().to_string(), "session titles", format!("{}: {e}", root.display()), "no titles from that folder's transcripts");
                    continue;
                }
            };
            for d in folders.flatten() { // fallback: a folder entry that cannot be read is left out
                let Ok(files) = std::fs::read_dir(d.path()) else { continue }; // fallback: a file among the project folders holds no transcripts
                for p in files.flatten().map(|f| f.path()) { // fallback: a folder entry that cannot be read is left out
                    let Some(sid) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else { continue }; // fallback: another kind of file is no transcript
                    if out.get(sid).is_none_or(|have| mtime(&p) > mtime(have)) {
                        out.insert(sid.to_string(), p);
                    }
                }
            }
        }
        out
    }

    /// The title in session `sid`'s transcript now, or None (no transcript, or never renamed).
    pub fn of(&mut self, places: &Places, sid: &str) -> Option<String> {
        if self.listed.is_none_or(|t| t.elapsed() >= INDEX_KEEP) {
            self.index = Self::list(places);
            self.listed = Some(Instant::now());
        }
        let path = self.index.get(sid)?;
        let r = self.read.entry(path.clone()).or_default();
        let got = std::fs::metadata(path).and_then(|m| {
            let size = m.len();
            if size != r.size {
                if size < r.size {
                    *r = Read1::default(); // rewritten: read it afresh
                }
                let (title, off) = newest(path, r.off, size)?;
                *r = Read1 { size, off, title: title.or_else(|| r.title.take()) };
            }
            Ok(())
        });
        if let Err(e) = got {
            fallback::used_once(&path.display().to_string(), "session title", format!("{}: {e}", path.display()), "the title last read, else the registry's name");
        }
        r.title.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(t: &str) -> String {
        format!("{{\"type\":\"custom-title\",\"customTitle\":\"{t}\",\"sessionId\":\"s\"}}\n")
    }

    // Expected values: the titles typed in here.
    #[test]
    fn the_newest_complete_record_is_found_across_chunks() {
        let p = crate::core::testutil::scratch("titles-chunks").join("s.jsonl");
        // a line longer than a chunk, then records far from the end
        let filler = format!("{{\"type\":\"user\",\"x\":\"{}\"}}\n", "y".repeat(3 * CHUNK as usize / 2));
        let mut text = rec("First") + &filler + &rec("Second") + &filler;
        std::fs::write(&p, &text).unwrap();
        let (t, off) = newest(&p, 0, text.len() as u64).unwrap();
        assert_eq!((t.as_deref(), off), (Some("Second"), text.len() as u64));
        // half-written: not yet a record, and read again once it is whole
        let whole = rec("Third");
        text += &whole[..whole.len() - 5];
        std::fs::write(&p, &text).unwrap();
        let (t, off2) = newest(&p, off, text.len() as u64).unwrap();
        assert_eq!((t, off2), (None, off));
        text += &whole[whole.len() - 5..];
        std::fs::write(&p, &text).unwrap();
        assert_eq!(newest(&p, off2, text.len() as u64).unwrap().0.as_deref(), Some("Third"));
    }

    #[test]
    fn retired_titles() {
        for t in ["Net mender (retired 25 Dec)", "Net mender (Retired 3 Jan) (WSL)", "Net mender (old)", "Net mender (OLD) (Windows)", "OLD · Net mender", "Old - Net mender - 2026-12-25", "old - Net mender - 2026-12-25"] {
            assert!(is_retired(t), "{t}");
        }
        for t in ["Net mender", "Retired nets", "Net mender (retired 25 Dec) helper", "Gold (olden)", "Cold storage", "old notes", "Net mender (old) helper", "GOLD · Net mender", "Older notes", "Old-school parser", "Gold - plan"] {
            assert!(!is_retired(t), "{t}");
        }
    }
}
