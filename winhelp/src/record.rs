//! The record of requests and events: one line per entry in `record.tsv` in the helper's data folder (`time<TAB>kind<TAB>detail`). The
//! page shows the last entries and links to the kept record (/winhelp/record: the last `KEEP` to `2 * KEEP` entries; the file is cut
//! to the same, so it never grows without limit). A file that cannot be read is set aside, not fatal (`Record::open_or_set_aside`).

use crate::UnixSecs;
use std::io::Write as _;
use std::path::PathBuf;

/// The kinds of entry. The one action is `StartRequested`; the rest are what the helper saw. `SignInStart` is read from records of
/// earlier builds only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The helper started (detail: its version).
    HelperStarted,
    /// An earlier build started Linux at its own start (sign-in); this build never does.
    SignInStart,
    /// Linux stopped (the helper did not stop it).
    LinuxStopped,
    /// A Start Linux request (detail: the address it came through: this PC or the private network; nothing tells a tap from a program).
    StartRequested,
    /// Linux runs again after a Start request.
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

    /// A kind's name; also the names earlier builds wrote (`start-tapped`, before 0.1.4's review fixes).
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "start-tapped" => Some(Kind::StartRequested),
            _ => Kind::ALL.into_iter().find(|k| k.name() == s),
        }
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
            Kind::HelperStarted => "Helper started".into(), // the version is in the record page's header
            Kind::SignInStart => "Linux started at sign-in (an earlier helper)".into(),
            Kind::LinuxStopped => "Linux stopped".into(),
            Kind::StartRequested => format!("Start asked {d}"),
            Kind::LinuxUp => "Linux is running again".into(),
            // review 4, 6: only what is known: a machine process appeared (Windows Sandbox makes one too), and who ran wsl.exe before
            Kind::StartedElsewhere if d.is_empty() => "A virtual machine process appeared, not from this page (no program is known to have started wsl.exe)".into(),
            Kind::StartedElsewhere => format!("A virtual machine came up after {d} started wsl.exe, not from this page"),
            Kind::StartFailed => format!("Linux did not start within {d} s; try Start Linux again"),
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

/// A line an earlier build wrote with the system's own error text (`Start Linux failed: ...` with more than a reason class, or any text
/// holding "(os error") as the line a client may be served: its reason class (`other error` when none matches). None: the line is fine.
fn without_os_text(detail: &str) -> Option<String> {
    const CLASSES: [&str; 4] = ["Windows refused the start", "wsl.exe not found", "timed out", "other error"];
    const START: &str = "Start Linux failed: ";
    if let Some(rest) = detail.strip_prefix(START) {
        return (!CLASSES.contains(&rest)).then(|| format!("{START}{}", crate::helper::reason_class(rest)));
    }
    detail.contains("(os error").then(|| crate::helper::reason_class(detail).to_string())
}

impl Record {
    /// In memory only (tests).
    pub fn memory() -> Record {
        Record { path: None, entries: Vec::new() }
    }

    /// Reads the file; if it cannot be read (a damaged line, an unknown kind), moves it aside to `record.tsv.damaged-TIME` and starts
    /// an empty record, so one bad file never stops the helper (review 2, R3). The second value says what was set aside, for the record.
    pub fn open_or_set_aside(path: PathBuf, now: UnixSecs) -> Result<(Record, Option<String>), String> {
        match Record::open(path.clone()) {
            Ok(r) => Ok((r, None)),
            Err(why) => {
                let aside = path.with_extension(format!("tsv.damaged-{now}"));
                std::fs::rename(&path, &aside).map_err(|e| format!("{why}; and it could not be moved aside to {}: {e}", aside.display()))?;
                let r = Record::open(path)?;
                Ok((r, Some(format!("the record could not be read ({why}); it was moved aside to {} and a new one started", aside.display()))))
            }
        }
    }

    /// `open_or_set_aside`, and if even that fails, a record in memory only (review 3: never a silent exit). The second value is
    /// what to say on the page, if anything.
    pub fn open_or_memory(path: PathBuf, now: UnixSecs) -> (Record, Option<String>) {
        match Record::open_or_set_aside(path, now) {
            Ok(r) => r,
            // fallback: the record cannot be kept on disk; the helper runs with it in memory and the page says so
            Err(e) => (Record::memory(), Some(format!("the record cannot be kept ({e}); this run's entries are not saved"))),
        }
    }

    /// Reads the file (a missing file is an empty record; a damaged line is an error naming it).
    pub fn open(path: PathBuf) -> Result<Record, String> {
        let entries = match std::fs::read_to_string(&path) {
            Ok(t) => t.lines().filter(|l| !l.is_empty()).map(parse_line).collect::<Result<Vec<_>, _>>().map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let mut r = Record { path: Some(path), entries };
        let mut changed = false;
        for e in &mut r.entries {
            if let Some(d) = without_os_text(&e.detail) {
                e.detail = d;
                changed = true;
            }
        }
        if r.entries.len() > 2 * KEEP {
            r.entries.drain(..r.entries.len() - KEEP);
            changed = true;
        }
        if changed {
            r.rewrite()?;
        }
        Ok(r)
    }

    /// Writes the whole record to a new file and renames it over the old.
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
            self.rewrite()?; // the file is cut too (review 2, R11), by a whole new file put in place in one rename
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

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("winhelp-rec-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Review 2, R3: a damaged file, or an earlier build's kind, does not stop the helper.
    #[test]
    fn a_damaged_record_is_set_aside_and_old_kinds_are_read() {
        let dir = scratch("aside");
        let p = dir.join("record.tsv");
        std::fs::write(&p, "10\tstart-tapped\ton this PC\n11\tsign-in-start\t\n").unwrap();
        let (r, note) = Record::open_or_set_aside(p.clone(), 20).unwrap();
        assert_eq!(note, None);
        assert_eq!(r.all()[0].kind, Kind::StartRequested, "the previous build's kind");
        std::fs::write(&p, "10\tlinux-up\t\n12\tno-such-kind\tx\n").unwrap();
        let (mut r, note) = Record::open_or_set_aside(p.clone(), 30).unwrap();
        assert!(note.unwrap().contains("moved aside"));
        assert!(r.all().is_empty());
        assert!(dir.join("record.tsv.damaged-30").exists());
        r.add(31, Kind::LinuxUp, "").unwrap();
        assert_eq!(Record::open(p).unwrap().all().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Confirming pass 2: lines an earlier build wrote with OS error text are cut to their reason class when the file is read, and the
    /// file is rewritten, so no served line holds OS text.
    #[test]
    fn old_lines_with_os_text_are_cut_to_their_class_at_start() {
        let dir = scratch("oldtext");
        let p = dir.join("record.tsv");
        std::fs::write(
            &p,
            "10\tproblem\tStart Linux failed: cannot start C:\\WINDOWS\\System32\\wsl.exe: Access is denied. (os error 5)\n\
             11\tproblem\tStart Linux failed: wsl.exe cannot be started (test)\n\
             12\tproblem\tStart Linux failed: timed out\n\
             13\tproblem\tcannot tell whether Linux runs (Access is denied. (os error 5)); the page is not shown\n\
             14\tlinux-up\t\n",
        )
        .unwrap();
        let r = Record::open(p.clone()).unwrap();
        let t: Vec<String> = r.all().iter().map(|e| e.text()).collect();
        assert_eq!(t[0], "Start Linux failed: Windows refused the start");
        assert_eq!(t[1], "Start Linux failed: other error");
        assert_eq!(t[2], "Start Linux failed: timed out", "a bare class stays");
        assert_eq!(t[3], "Windows refused the start", "any other line with OS text becomes its class");
        let file = std::fs::read_to_string(&p).unwrap();
        assert!(!file.contains("os error") && !file.contains("System32"), "the file itself is rewritten: {file}");
        assert!(!dir.join("record.tsv.new").exists(), "written atomically, nothing left beside");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Review 3: a record that can be neither read nor moved aside gives one in memory and a sentence for the page.
    #[test]
    fn a_record_that_cannot_be_moved_aside_runs_in_memory() {
        let dir = scratch("memory");
        let p = dir.join("record.tsv");
        std::fs::create_dir_all(p.join("x")).unwrap(); // a folder: cannot be read as the record
        std::fs::create_dir_all(dir.join("record.tsv.damaged-40").join("y")).unwrap(); // and the aside name is taken
        let (mut r, note) = Record::open_or_memory(p.clone(), 40);
        let note = note.expect("the page is told");
        assert!(note.contains("cannot be kept") && note.contains("not saved"), "{note}");
        r.add(41, Kind::LinuxUp, "").expect("the record in memory works");
        assert_eq!(r.all().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Review 2, R11: the file is cut as the memory is, so it never grows without limit.
    #[test]
    fn the_file_is_cut_with_the_record() {
        let dir = scratch("cut");
        let p = dir.join("record.tsv");
        let mut r = Record::open(p.clone()).unwrap();
        for i in 0..5000 {
            r.add(i, Kind::Problem, "x").unwrap();
        }
        let lines = std::fs::read_to_string(&p).unwrap().lines().count();
        assert!(lines <= 2 * KEEP, "{lines} lines on disk");
        assert_eq!(Record::open(p).unwrap().all().len(), r.all().len());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_line_is_an_error() {
        assert!(parse_line("12\tno-such-kind\tx").is_err());
        assert!(parse_line("x\tlinux-up\t").is_err());
        assert!(parse_line("12\tlinux-up").is_err());
    }
}
