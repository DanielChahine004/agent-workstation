//! The record of requests and events: one line per entry in `record.tsv` in the helper's data folder (`time<TAB>kind<TAB>detail`). The
//! page shows the last entries and links to the whole record (/winhelp/record).

use crate::UnixSecs;
use std::io::Write as _;
use std::path::PathBuf;

/// The kinds of entry. The one action is `StartRequested`; the rest are what the helper saw or did by itself (`SignInStart`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The helper started (detail: its version).
    HelperStarted,
    /// The helper started Linux at its own start, as the old Startup entry did at each sign-in.
    SignInStart,
    /// Linux stopped (the helper did not stop it).
    LinuxStopped,
    /// A Start Linux request (detail: the address it came through: this PC or the private network; nothing tells a tap from a program).
    StartRequested,
    /// Linux runs again after a tap or the sign-in start.
    LinuxUp,
    /// Linux came up with no tap here (detail: the program that started it, when known).
    StartedElsewhere,
    /// Linux did not come up within the wait after a tap.
    StartFailed,
    /// Something the helper could not do (detail: what and why).
    Problem,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::HelperStarted,
        Kind::SignInStart,
        Kind::LinuxStopped,
        Kind::StartRequested,
        Kind::LinuxUp,
        Kind::StartedElsewhere,
        Kind::StartFailed,
        Kind::Problem,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Kind::HelperStarted => "helper-started",
            Kind::SignInStart => "sign-in-start",
            Kind::LinuxStopped => "linux-stopped",
            Kind::StartRequested => "start-requested",
            Kind::LinuxUp => "linux-up",
            Kind::StartedElsewhere => "started-elsewhere",
            Kind::StartFailed => "start-failed",
            Kind::Problem => "problem",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub at: UnixSecs,
    pub kind: Kind,
    pub detail: String,
}

impl Entry {
    /// The line the page shows.
    pub fn text(&self) -> String {
        let d = &self.detail;
        match self.kind {
            Kind::HelperStarted => format!("Helper {d} started"),
            Kind::SignInStart => "Linux started at sign-in, to keep it running".into(),
            Kind::LinuxStopped => "Linux stopped".into(),
            Kind::StartRequested => format!("Start Linux requested {d}"),
            Kind::LinuxUp => "Linux is running again".into(),
            Kind::StartedElsewhere if d.is_empty() => "Linux was started by another program (not known which)".into(),
            Kind::StartedElsewhere => format!("Linux was started by {d}, not from this page"),
            Kind::StartFailed => format!("Linux did not start within {d} s; tap Start Linux again"),
            Kind::Problem => d.clone(),
        }
    }
}

/// Tabs and line breaks would break the line format: each becomes a space.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c }).collect()
}

pub fn parse_line(line: &str) -> Result<Entry, String> {
    let mut it = line.splitn(3, '\t');
    let (Some(at), Some(kind), Some(detail)) = (it.next(), it.next(), it.next()) else {
        return Err(format!("record line has fewer than 3 fields: {line:?}"));
    };
    let at = at.parse::<UnixSecs>().map_err(|e| format!("record line time {at:?}: {e}"))?;
    let kind = Kind::parse(kind).ok_or_else(|| format!("record line kind {kind:?} is not one of the known kinds"))?;
    Ok(Entry { at, kind, detail: detail.to_string() })
}

/// Entries kept in memory and in the file; the file is cut to the last `KEEP` lines when it passes twice that.
pub const KEEP: usize = 500;

pub struct Record {
    path: Option<PathBuf>,
    entries: Vec<Entry>,
}

impl Record {
    /// In memory only (tests).
    pub fn memory() -> Record {
        Record { path: None, entries: Vec::new() }
    }

    /// Reads the file (a missing file is an empty record; a damaged line is an error naming it).
    pub fn open(path: PathBuf) -> Result<Record, String> {
        let entries = match std::fs::read_to_string(&path) {
            Ok(t) => t.lines().filter(|l| !l.is_empty()).map(parse_line).collect::<Result<Vec<_>, _>>().map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let mut r = Record { path: Some(path), entries };
        if r.entries.len() > 2 * KEEP {
            r.entries.drain(..r.entries.len() - KEEP);
            r.rewrite()?;
        }
        Ok(r)
    }

    fn rewrite(&self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let text: String = self.entries.iter().map(|e| format!("{}\t{}\t{}\n", e.at, e.kind.name(), e.detail)).collect();
        let tmp = path.with_extension("tsv.new");
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
    }

    /// Adds an entry, in memory and at the end of the file.
    pub fn add(&mut self, at: UnixSecs, kind: Kind, detail: &str) -> Result<(), String> {
        let e = Entry { at, kind, detail: clean(detail) };
        if let Some(path) = &self.path {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
            writeln!(f, "{}\t{}\t{}", e.at, e.kind.name(), e.detail).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
        }
        self.entries.push(e);
        if self.entries.len() > 2 * KEEP {
            self.entries.drain(..self.entries.len() - KEEP);
        }
        Ok(())
    }

    /// Every entry kept, oldest first.
    pub fn all(&self) -> &[Entry] {
        &self.entries
    }

    /// The last `n` entries, oldest first.
    pub fn last(&self, n: usize) -> &[Entry] {
        &self.entries[self.entries.len().saturating_sub(n)..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.name()), Some(k));
        }
    }

    #[test]
    fn file_round_trip_and_tabs_cleaned() {
        let dir = std::env::temp_dir().join(format!("winhelp-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("record.tsv");
        std::fs::remove_file(&p).ok();
        let mut r = Record::open(p.clone()).unwrap();
        r.add(10, Kind::StartRequested, "on\tthis PC\n").unwrap();
        r.add(11, Kind::LinuxUp, "").unwrap();
        let r2 = Record::open(p.clone()).unwrap();
        assert_eq!(r2.last(5).len(), 2);
        assert_eq!(r2.last(5)[0].detail, "on this PC ");
        assert_eq!(r2.last(1)[0].kind, Kind::LinuxUp);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_line_is_an_error() {
        assert!(parse_line("12\tno-such-kind\tx").is_err());
        assert!(parse_line("x\tlinux-up\t").is_err());
        assert!(parse_line("12\tlinux-up").is_err());
    }
}
