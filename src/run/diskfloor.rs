//! The disk floor (`disk_floor`): a job is not accepted and not started while a disk it would fill has less than that free.
//! `job run --queue` is accepted all the same, and its runner waits for room.
//! The disks: the one holding the job's folder, the one holding the state folder and, under WSL, the Windows drive holding the
//! WSL disk file, which every write inside WSL can grow.

use super::preflight::wsl_image;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::units::{fmt_bytes, parse_size};
use crate::core::{fallback, Error, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

/// The record key of `--force-disk`.
pub const FORCE_KEY: &str = "force_disk";

/// Which disk a reading is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A Windows drive under `<mnt>`, by its upper-case letter.
    Drive(char),
    /// The WSL virtual disk (`/`).
    Wsl,
    /// The file system holding the named thing.
    Holding(&'static str),
    /// The free space a test states.
    Test,
}

impl Place {
    pub fn name(&self) -> String {
        match self {
            Place::Drive(l) => format!("drive {l}:"),
            Place::Wsl => "the WSL disk".into(),
            Place::Holding(what) => format!("the disk holding {what}"),
            Place::Test => "the test disk".into(),
        }
    }

    fn free(self, free: u64) -> Free {
        Free { name: self.name(), at: self, free }
    }
}

/// One disk's free space in bytes, under the name a refusal gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Free {
    pub at: Place,
    pub name: String,
    pub free: u64,
}

/// A disk under the floor.
#[derive(Debug, Clone, PartialEq)]
pub struct Low {
    pub disk: Free,
    pub floor: u64,
}

impl Low {
    fn fact(&self) -> String {
        format!("{} has {} free, under the disk floor of {} (config key disk_floor)", self.disk.name, fmt_bytes(Some(self.disk.free as f64)), fmt_bytes(Some(self.floor as f64)))
    }

    /// The refusal and the waiting reason on the command line.
    pub fn why(&self) -> String {
        format!("{}: free space, or add --force-disk for this one job", self.fact())
    }

    /// The refusal the dashboard shows (no command-line flag to name).
    pub fn page(&self) -> String {
        format!("{}: free space first", self.fact())
    }
}

/// The disk with the least free space among those under `floor`.
pub fn lowest(floor: u64, disks: Vec<Free>) -> Option<Low> {
    disks.into_iter().filter(|d| d.free < floor).min_by_key(|d| d.free).map(|disk| Low { disk, floor })
}

/// The disk under the floor for a job in `job_dir`, or None. A floor of 0 reads nothing.
pub fn low(cfg: &Config, job_dir: &Path) -> Result<Option<Low>> {
    let floor = cfg.disk_floor.bytes();
    if floor == 0 {
        return Ok(None);
    }
    let disks = match &cfg.test_free {
        Some(file) => {
            let text = std::fs::read_to_string(file).map_err(|e| Error::io("read", file, e))?;
            vec![Place::Test.free(parse_size(&text)?)]
        }
        None => read(cfg, job_dir, under_wsl()?, Path::new("/mnt"))?,
    };
    Ok(lowest(floor, disks))
}

/// [`low`] for a job's record: None for a job let through with `--force-disk`, and for a job on another machine (`--on`), which
/// writes only its log here; that machine's own limit is its `min_free_gb`.
pub fn low_for(cfg: &Config, rec: &JobRecord) -> Result<Option<Low>> {
    if rec.bool(FORCE_KEY) == Some(true) || on_machine(rec) {
        return Ok(None);
    }
    // fallback: a record with no folder has none to read; the preflight refuses it by name
    low(cfg, Path::new(rec.str("cwd").unwrap_or("")))
}

/// Whether the job runs on another machine (`job run --on`), so its output is not on these disks.
pub fn on_machine(rec: &JobRecord) -> bool {
    rec.str("on").is_some_and(|o| !o.is_empty())
}

pub(crate) fn under_wsl() -> Result<bool> {
    let p = Path::new("/proc/sys/kernel/osrelease");
    match std::fs::read_to_string(p) {
        Ok(t) => Ok(t.to_ascii_lowercase().contains("microsoft")),
        // fallback: a system without /proc (macOS) is not WSL
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io("read", p, e)),
    }
}

/// The drive letter of a path on the Windows drive mounted at `<mnt>/x`.
pub(crate) fn drive_letter(path: &Path, mnt: &Path) -> Option<char> {
    // fallback: a path that is not under `mnt` is on no Windows drive
    match path.strip_prefix(mnt).ok()?.components().next()? {
        Component::Normal(n) if n.len() == 1 => n.to_string_lossy().chars().next().map(|c| c.to_ascii_uppercase()),
        _ => None,
    }
}

/// The free space of the disk holding `path`, or, where `path` does not exist yet, its nearest existing parent.
pub(crate) fn disk_of(path: &Path, holding: &'static str, wsl: bool, mnt: &Path) -> Result<Free> {
    let mut at = path;
    let stat = loop {
        match rustix::fs::statvfs(at) {
            Ok(s) => break s,
            Err(rustix::io::Errno::NOENT) if at.parent().is_some_and(|p| !p.as_os_str().is_empty()) => at = at.parent().expect("checked"),
            Err(e) => return Err(Error::io("statvfs", at, e.into())),
        }
    };
    let on_drive = if wsl { drive_letter(at, mnt) } else { None };
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).map_err(|e| Error::io("stat", p, e));
    let place = match on_drive {
        Some(letter) => Place::Drive(letter),
        None if wsl && dev(at)? == dev(Path::new("/"))? => Place::Wsl,
        None => Place::Holding(holding),
    };
    Ok(place.free(stat.f_bavail * stat.f_frsize))
}

/// The disks a job in `job_dir` would fill. An empty `job_dir` names no folder.
fn read(cfg: &Config, job_dir: &Path, wsl: bool, mnt: &Path) -> Result<Vec<Free>> {
    let mut disks = Vec::new();
    if !job_dir.as_os_str().is_empty() {
        disks.push(disk_of(job_dir, "the job's folder", wsl, mnt)?);
    }
    disks.push(disk_of(&cfg.state_dir, "the state folder", wsl, mnt)?);
    if !wsl {
        return Ok(disks);
    }
    match wsl_image(cfg, mnt) {
        (Some((image, _)), _) => {
            let d = disk_of(&image, "the WSL disk file", wsl, mnt)?;
            // fallback: a configured image outside /mnt has no drive letter
            let place = drive_letter(&image, mnt).map_or(Place::Holding("the WSL disk file"), Place::Drive);
            disks.push(place.free(d.free));
        }
        (None, problems) => {
            let mut cause = "cannot find the WSL disk file, so its Windows drive is not checked (set `wsl_vhdx`)".to_string();
            for (p, why) in problems {
                cause += &format!("; {p}: {why}");
            }
            fallback::used_once(&mnt.display().to_string(), "disk floor", cause, "the job's folder and the state folder only");
        }
    }
    Ok(disks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn cfg(dir: &Path, extra: &[(&str, &str)]) -> Config {
        Config::parse(None, "test", &|k| match k {
            "HOME" => Some(dir.display().to_string()),
            _ => extra.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()),
        })
        .unwrap()
    }

    fn free(name: &str, gib: u64) -> Free {
        Free { at: Place::Test, name: name.into(), free: gib << 30 }
    }

    #[test]
    fn the_fullest_disk_under_the_floor_is_named_and_one_at_the_floor_passes() {
        let low = lowest(15 << 30, vec![free("a", 20), free("b", 12), free("c", 3)]).unwrap();
        assert_eq!(low.why(), "c has 3.0G free, under the disk floor of 15.0G (config key disk_floor): free space, or add --force-disk for this one job");
        assert_eq!(low.page(), "c has 3.0G free, under the disk floor of 15.0G (config key disk_floor): free space first");
        assert_eq!(lowest(15 << 30, vec![free("a", 15)]), None);
    }

    #[test]
    fn under_wsl_the_drive_of_the_disk_file_is_checked() {
        let d = scratch("floor_image");
        let at = d.join("mnt/q/Users/u/AppData/Local/wsl/x");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("ext4.vhdx"), b"x").unwrap();
        let disks = read(&cfg(&d, &[]), &d.join("no/such/folder"), true, &d.join("mnt")).unwrap();
        assert_eq!(disks.len(), 3, "{disks:?}");
        assert_eq!(disks[2].name, "drive Q:");
    }

    #[test]
    fn a_disk_file_that_cannot_be_found_is_a_counted_fallback_and_the_other_two_are_checked() {
        let d = scratch("floor_no_image");
        std::fs::create_dir_all(d.join("mnt")).unwrap();
        let before = fallback::own::count();
        assert_eq!(read(&cfg(&d, &[]), &d, true, &d.join("mnt")).unwrap().len(), 2);
        assert_eq!(fallback::own::count(), before + 1);
        assert_eq!(read(&cfg(&d, &[]), &d, true, &d.join("mnt")).unwrap().len(), 2);
        assert_eq!(fallback::own::count(), before + 1, "said once");
        assert_eq!(read(&cfg(&d, &[]), &d, false, &d.join("mnt")).unwrap().len(), 2);
    }

    #[test]
    fn a_floor_of_0_reads_nothing() {
        let d = scratch("floor_off");
        let c = cfg(&d, &[("JOB_DISK_FLOOR", "0"), ("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", "/no/such/file")]);
        assert_eq!(low(&c, &d).unwrap(), None);
    }

    #[test]
    fn the_free_space_of_a_test_is_read_only_on_a_test_server() {
        let d = scratch("floor_seam");
        assert_eq!(cfg(&d, &[("JOBRS_TEST_FREE", "/f")]).test_free, None);
        assert_eq!(cfg(&d, &[("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", "/f")]).test_free, Some("/f".into()));
    }
}
