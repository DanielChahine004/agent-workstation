//! The disk warning (`disk_warn`): when the free space of a disk crosses under the line the user is told once, then not again until
//! that disk has had more than the line plus [`REARM_GAP`] free. While it stands its words follow each reading of the disk, and end
//! with who acts: `disk_warn_note`, else [`NO_ACT`]. The disks are the floor's (`run::diskfloor`) less a job's folder:
//! the one holding the state folder and, under WSL, the Windows drive holding the WSL disk file.
//!
//! Flow: the dashboard server's sample -> [`watched`] (from its disks reading) -> [`step`] against `disk_warn.json` of the state
//! folder -> `machine.disks.warned` of the status -> the push add-on sends each once (`push::notify`), and each is one item of the
//! status `waiting` list (`web::docs`; the page's Waiting on you, the phone connector). Nothing dismisses a warning: it leaves both
//! lists when the disk is back above the line.

use super::diskfloor::{disk_of, drive_letter, under_wsl, Place};
use super::preflight::Disks;
use crate::core::config::Config;
use crate::core::state::{is_shadow, write_atomic, Mode};
use crate::core::units::parse_size;
use crate::core::{fallback, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Above the line by more than this, a disk is warned of anew at its next crossing.
pub const REARM_GAP: u64 = 5 << 30;
/// The last line without a `disk_warn_note`: the card has no button.
const NO_ACT: &str = "Nothing to tap here: freeing space is done from the PC.";
/// In the state folder.
pub const FILE: &str = "disk_warn.json";

/// The WSL disk file on the watched drive: its size, and the bytes the Linux disk in it uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub bytes: u64,
    pub used: u64,
}

/// One watched disk as last read.
#[derive(Debug, Clone, PartialEq)]
pub struct Watched {
    pub at: Place,
    pub free: u64,
    pub image: Option<Image>,
}

/// A warning given: when the disk crossed the line, and the words at its last reading under the line (for when it cannot be read).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Given {
    pub warned_at: f64,
    pub notice: String,
}

/// A warning that stands: its disk is not back above the line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Raised {
    pub disk: String,
    pub warned_at: f64,
    pub notice: String,
}

/// The disks warned of and not yet armed again, by [`key`].
pub type Book = BTreeMap<String, Given>;

/// `C:` as the status volumes name a drive.
fn key(at: &Place) -> String {
    match at {
        Place::Drive(l) => format!("{l}:"),
        other => other.name(),
    }
}

/// Bytes as GB of 2^30 with one decimal, rounded down so that a disk under the line never reads as the line.
fn gb(b: u64) -> String {
    format!("{:.1}", ((b as f64 / (1u64 << 30) as f64) * 10.0).floor() / 10.0)
}

/// A disk file's size in whole GB of 2^30.
fn whole_gb(b: u64) -> String {
    format!("{:.0}", b as f64 / (1u64 << 30) as f64)
}

fn notice(line: u64, d: &Watched) -> String {
    let name = key(&d.at);
    let mut chars = name.chars();
    let name: String = chars.next().into_iter().flat_map(char::to_uppercase).chain(chars).collect();
    let line = gb(line);
    let head = format!("{name} has {} GB free (line {} GB).", gb(d.free), line.strip_suffix(".0").unwrap_or(&line)); // fallback: a line that is no whole number keeps its decimal
    match &d.image {
        Some(i) => format!("{head} The Linux disk file is {} GB ({} GB used inside).", whole_gb(i.bytes), whole_gb(i.used)),
        None => format!("{head} Free some space."),
    }
}

/// The warnings held by a status's `machine.disks`. The `warned` key is there only while some disk is warned of, so no key is no
/// warning; a `warned` that is there and is not a list of warnings is an error.
pub fn raised_in(disks: Option<&Value>) -> Result<Vec<Raised>> {
    match disks.and_then(|d| d.get("warned")) {
        None => Ok(Vec::new()), // fallback: none, the status format leaves `warned` out while no disk is warned
        Some(w) => Vec::<Raised>::deserialize(w).map_err(|e| Error::Other(format!("the status's disk warnings cannot be read: {e}"))),
    }
}

/// One look at `disks`: the crossings and the words at this reading are written into `book` and re-armed disks leave it. Returns
/// the warnings that stand, each ending with `note` or else [`NO_ACT`], and whether `book` changed. A disk that is not in `disks` (it could
/// not be read) keeps its state and words.
pub fn step(line: u64, note: Option<&str>, book: &mut Book, disks: &[Watched], now: f64) -> (Vec<Raised>, bool) {
    let mut changed = false;
    for d in disks {
        let k = key(&d.at);
        if d.free > line.saturating_add(REARM_GAP) {
            changed |= book.remove(&k).is_some();
        } else if d.free < line {
            let words = notice(line, d);
            let warned_at = book.get(&k).map_or(now, |g| g.warned_at); // fallback: no entry is a crossing now
            let given = Given { warned_at, notice: words };
            if book.get(&k) != Some(&given) {
                book.insert(k, given);
                changed = true;
            }
        }
    }
    let above = |k: &str| disks.iter().any(|d| key(&d.at) == k && d.free >= line);
    let last = note.unwrap_or(NO_ACT); // fallback: no owner note is the stock line
    let standing = book.iter().filter(|(k, _)| !above(k)).map(|(k, g)| Raised { disk: k.clone(), warned_at: g.warned_at, notice: format!("{}\n{last}", g.notice) }).collect();
    (standing, changed)
}

/// The watched disks, from the server's reading of them (no second search for the disk file, no second look at its drive).
fn watched_in(cfg: &Config, disks: &Disks, wsl: bool, mnt: &Path) -> Result<Vec<Watched>> {
    let state = disk_of(&cfg.state_dir, "the state folder", wsl, mnt)?;
    let mut out = vec![Watched { at: state.at, free: state.free, image: None }];
    if !wsl {
        return Ok(out);
    }
    let (Some(path), Some(bytes)) = (&disks.wsl.image_path, disks.wsl.image) else {
        let cause = "cannot find the WSL disk file, so its Windows drive is not watched (set `wsl_vhdx`)";
        fallback::used_once(&mnt.display().to_string(), "disk warning", cause, "the state folder's disk only");
        return Ok(out);
    };
    let (at, free) = match drive_letter(path, mnt) {
        // a drive that could not be read is in the reading's `unreadable`, and keeps its state
        Some(l) => match disks.volumes.iter().find(|v| v.name == format!("{l}:")) {
            Some(v) => (Place::Drive(l), v.free),
            None => return Ok(out),
        },
        None => (Place::Holding("the WSL disk file"), disk_of(path, "the WSL disk file", wsl, mnt)?.free),
    };
    out.retain(|d| d.at != at);
    out.push(Watched { at, free, image: Some(Image { bytes, used: disks.wsl.used }) });
    Ok(out)
}

fn watched(cfg: &Config, disks: &Disks) -> Result<Vec<Watched>> {
    if let Some(file) = &cfg.test_free {
        let text = std::fs::read_to_string(file).map_err(|e| Error::io("read", file, e))?;
        return Ok(vec![Watched { at: Place::Test, free: parse_size(&text)?, image: None }]);
    }
    watched_in(cfg, disks, under_wsl()?, Path::new("/mnt"))
}

fn load(path: &Path) -> Result<Book> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Book::new()),
        Err(e) => return Err(Error::io("read", path, e)),
    };
    serde_json::from_str(&text).map_err(|e| Error::Other(format!("{}: {e} (remove the file to start again)", path.display())))
}

/// The warnings that stand now, with the crossings and their words recorded. A line of 0 reads and writes nothing; a shadow server writes nothing.
pub fn check(cfg: &Config, disks: &Disks, now: f64) -> Result<Vec<Raised>> {
    let line = cfg.disk_warn.bytes();
    if line == 0 {
        return Ok(Vec::new());
    }
    let path = cfg.state_dir.join(FILE);
    let mut book = load(&path)?;
    let (standing, changed) = step(line, cfg.disk_warn_note.as_deref(), &mut book, &watched(cfg, disks)?, now);
    if changed && !is_shadow() {
        write_atomic(&path, serde_json::to_string(&book).expect("JSON serialises").as_bytes(), Mode::Default)?;
    }
    Ok(standing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use crate::run::preflight::{Volume, Wsl};

    const G: u64 = 1 << 30;
    const LINE: u64 = 55 * G;

    fn drive_c(free: u64) -> Vec<Watched> {
        vec![Watched { at: Place::Drive('C'), free, image: Some(Image { bytes: 613 * G, used: 542 * G }) }]
    }

    const TEXT: &str = "C: has 54.2 GB free (line 55 GB). The Linux disk file is 613 GB (542 GB used inside).\nNothing to tap here: freeing space is done from the PC.";

    // 54.2 GB
    const LOW: u64 = 58_197_000_000;

    #[test]
    fn a_crossing_raises_one_notice_and_ten_looks_under_the_line_no_more() {
        let mut book = Book::new();
        assert_eq!(step(LINE, None, &mut book, &drive_c(100 * G), 1.0), (vec![], false));
        assert_eq!(step(LINE, None, &mut book, &drive_c(LINE), 2.0), (vec![], false), "at the line is not below it");
        let (standing, changed) = step(LINE, None, &mut book, &drive_c(LOW), 3.0);
        assert!(changed);
        assert_eq!(standing, [Raised { disk: "C:".into(), warned_at: 3.0, notice: TEXT.into() }]);
        assert_eq!(step(LINE, None, &mut book, &drive_c(LOW), 4.0), (standing, false), "the same reading writes nothing");
        // 41.6 GB, later in the same crossing
        let (later, changed) = step(LINE, None, &mut book, &drive_c(417 * G / 10 - (1 << 20)), 5.0);
        assert!(changed);
        let text = "C: has 41.6 GB free (line 55 GB). The Linux disk file is 613 GB (542 GB used inside).\nNothing to tap here: freeing space is done from the PC.";
        assert_eq!(later, [Raised { disk: "C:".into(), warned_at: 3.0, notice: text.into() }]);
        assert_eq!(step(LINE, None, &mut book, &[], 20.0), (later, false), "a disk that cannot be read keeps its warning and words");
    }

    #[test]
    fn drive_c_at_34g_with_and_without_an_owner_note() {
        let head = "C: has 34.0 GB free (line 55 GB). The Linux disk file is 613 GB (542 GB used inside).";
        let words = |note| step(LINE, note, &mut Book::new(), &drive_c(34 * G), 1.0).0[0].notice.clone();
        assert_eq!(words(None), format!("{head}\nNothing to tap here: freeing space is done from the PC."));
        assert_eq!(words(Some("Owner: NAME; options come by question.")), format!("{head}\nOwner: NAME; options come by question."));
    }

    #[test]
    fn it_clears_above_the_line_and_is_armed_again_only_above_the_line_plus_5g() {
        let mut book = Book::new();
        step(LINE, None, &mut book, &drive_c(LOW), 1.0);
        assert_eq!(step(LINE, None, &mut book, &drive_c(60 * G), 2.0), (vec![], false), "line + 5 GB exactly does not arm");
        assert_eq!(step(LINE, None, &mut book, &drive_c(LOW), 3.0).0[0].warned_at, 1.0, "the same crossing");
        assert_eq!(step(LINE, None, &mut book, &drive_c(60 * G + 1), 4.0), (vec![], true));
        assert_eq!(step(LINE, None, &mut book, &drive_c(LOW), 5.0).0[0].warned_at, 5.0, "a second notice");
    }

    #[test]
    fn a_disk_with_no_disk_file_is_told_to_free_space() {
        let d = [Watched { at: Place::Wsl, free: 3 * G + G / 2, image: None }];
        assert_eq!(step(LINE, None, &mut Book::new(), &d, 1.0).0[0].notice, "The WSL disk has 3.5 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.");
    }

    fn cfg(dir: &Path, extra: &[(&str, &str)]) -> Config {
        Config::parse(None, "test", &|k| match k {
            "HOME" => Some(dir.display().to_string()),
            "JOBS_STATE" => Some(dir.join("state").display().to_string()),
            _ => extra.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()),
        })
        .unwrap()
    }

    fn no_disks() -> Disks {
        Disks { volumes: vec![], unreadable: vec![], image_problems: vec![], wsl: Wsl { used: 0, total: 0, free: 0, image: None, image_drive: None, image_path: None } }
    }

    #[test]
    fn a_restart_between_looks_does_not_repeat_the_notice() {
        let d = scratch("warn_restart");
        std::fs::create_dir_all(d.join("state")).unwrap();
        let free = d.join("free");
        std::fs::write(&free, "54G").unwrap();
        let env = [("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", free.to_str().unwrap())];
        let first = check(&cfg(&d, &env), &no_disks(), 10.0).unwrap();
        assert_eq!(first.len(), 1);
        // a new config and no memory of the first look: only the state file
        assert_eq!(check(&cfg(&d, &env), &no_disks(), 99.0).unwrap(), first);
        std::fs::write(d.join("state").join(FILE), "nonsense").unwrap();
        let e = check(&cfg(&d, &env), &no_disks(), 100.0).unwrap_err().to_string();
        assert!(e.contains(FILE), "{e}");
    }

    #[test]
    fn the_text_follows_the_reading_within_one_crossing() {
        let d = scratch("warn_follows");
        std::fs::create_dir_all(d.join("state")).unwrap();
        let free = d.join("free");
        let env = [("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", free.to_str().unwrap())];
        std::fs::write(&free, "54.9G").unwrap();
        let first = check(&cfg(&d, &env), &no_disks(), 10.0).unwrap();
        assert_eq!(first[0].notice, "The test disk has 54.8 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.");
        std::fs::write(&free, "41.7G").unwrap();
        let later = check(&cfg(&d, &env), &no_disks(), 99.0).unwrap();
        let text = "The test disk has 41.6 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.";
        assert_eq!((later[0].notice.as_str(), later[0].warned_at), (text, 10.0));
    }

    #[test]
    fn the_last_line_is_the_owner_note_and_without_one_says_there_is_nothing_to_tap() {
        let d = scratch("warn_note");
        std::fs::create_dir_all(d.join("state")).unwrap();
        let free = d.join("free");
        std::fs::write(&free, "54G").unwrap();
        let mut env = vec![("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", free.to_str().unwrap())];
        let head = "The test disk has 54.0 GB free (line 55 GB). Free some space.";
        let words = |env: &[(&str, &str)]| check(&cfg(&d, env), &no_disks(), 1.0).unwrap()[0].notice.clone();
        let plain = format!("{head}\nNothing to tap here: freeing space is done from the PC.");
        assert_eq!(words(&env), plain);
        env.push(("JOB_DISK_WARN_NOTE", "Owner: NAME; options come by question."));
        assert_eq!(words(&env), format!("{head}\nOwner: NAME; options come by question."));
        env.pop();
        let empty = Config::parse(Some("disk_warn_note = \" \""), "test", &|k| match k {
            "HOME" => Some(d.display().to_string()),
            "JOBS_STATE" => Some(d.join("state").display().to_string()),
            _ => env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()),
        })
        .unwrap();
        assert_eq!(check(&empty, &no_disks(), 2.0).unwrap()[0].notice, plain, "a blank note still leaves the card saying what to do");
    }

    #[test]
    fn no_warned_key_is_no_warning_and_a_malformed_one_is_an_error() {
        use serde_json::json;
        assert_eq!(raised_in(None).unwrap(), vec![]);
        assert_eq!(raised_in(Some(&json!({"warn": 1}))).unwrap(), vec![]);
        let ok = json!({"warned": [{"disk": "C:", "warned_at": 3.0, "notice": "n"}]});
        assert_eq!(raised_in(Some(&ok)).unwrap(), [Raised { disk: "C:".into(), warned_at: 3.0, notice: "n".into() }]);
        for bad in [json!({"warned": null}), json!({"warned": {}}), json!({"warned": [{"disk": "C:"}]})] {
            let e = raised_in(Some(&bad)).unwrap_err().to_string();
            assert!(e.contains("disk warnings cannot be read"), "{bad}: {e}");
        }
    }

    #[test]
    fn a_line_of_0_reads_and_writes_nothing() {
        let d = scratch("warn_off");
        let c = cfg(&d, &[("JOB_DISK_WARN", "0"), ("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", "/no/such/file")]);
        assert_eq!(check(&c, &no_disks(), 1.0).unwrap(), vec![]);
        assert!(!d.join("state").join(FILE).exists());
    }

    #[test]
    fn under_wsl_the_drive_of_the_disk_file_is_watched_with_the_volumes_free_space() {
        let d = scratch("warn_image");
        let path = d.join("mnt/q/x/ext4.vhdx");
        let mut disks = no_disks();
        disks.volumes = vec![Volume { name: "Q:".into(), total: 900 * G, free: 41 * G }];
        disks.wsl.image = Some(566 * G);
        disks.wsl.image_path = Some(path);
        disks.wsl.used = 500 * G;
        let got = watched_in(&cfg(&d, &[]), &disks, true, &d.join("mnt")).unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[1], Watched { at: Place::Drive('Q'), free: 41 * G, image: Some(Image { bytes: 566 * G, used: 500 * G }) });
        assert_eq!(watched_in(&cfg(&d, &[]), &disks, false, &d.join("mnt")).unwrap().len(), 1);
    }

    /// The dry run against this machine's disks: prints, sends nothing, writes nothing.
    /// `cargo test --lib -- --ignored --nocapture dry_run_on_this_machine`
    #[test]
    #[ignore = "reads the real disks; run by hand"]
    fn dry_run_on_this_machine() {
        let cfg = Config::load().unwrap();
        let disks = crate::run::preflight::read_disks(&cfg).unwrap();
        let seen = watched(&cfg, &disks).unwrap();
        let line = cfg.disk_warn.bytes();
        for d in &seen {
            println!("watched: {} free {} GB, image {:?}", key(&d.at), gb(d.free), d.image);
        }
        println!("line {} GB; would send now: {:#?}", gb(line), step(line, cfg.disk_warn_note.as_deref(), &mut Book::new(), &seen, 0.0).0);
        for d in seen.iter().filter(|d| d.image.is_some()) {
            println!("text at today's numbers if the line were crossed: {}", notice(line, d));
        }
    }
}
