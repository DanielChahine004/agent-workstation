//! Checks before a job starts: its directory, its pixi manifest, memory that can never fit, disk for `--disk`.

use super::backend::Backend;
use super::diskfloor;
use super::memcheck;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::units::{fmt_bytes, DiskFloor};
use crate::core::{Error, Result};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Margin that must stay free after a job's `--disk`: the larger of 15 GiB and 5 % of the disk.
pub const DISK_MARGIN_MIN: f64 = 15.0 * 1073741824.0;
pub const DISK_MARGIN_FRAC: f64 = 0.05;

#[derive(Debug, Clone, PartialEq)]
pub struct Volume {
    pub name: String,
    pub total: u64,
    pub free: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wsl {
    pub used: u64,
    pub total: u64,
    pub free: u64,
    /// Size of the WSL disk image file on a Windows drive, and that drive's name (`C:`).
    pub image: Option<u64>,
    pub image_drive: Option<String>,
    /// Where the image file is (the disk tree grafts the Linux tree onto it).
    pub image_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Disks {
    pub volumes: Vec<Volume>,
    /// Drives under `/mnt` that could not be read (name `D:`, cause): a `--disk` check on one of them is refused, not skipped.
    pub unreadable: Vec<(String, String)>,
    /// Folders and files that were looked at for the WSL disk image and could not be read (path, cause); the search went on past each.
    pub image_problems: Vec<(String, String)>,
    pub wsl: Wsl,
}

fn statvfs(p: &Path) -> Result<rustix::fs::StatVfs> {
    rustix::fs::statvfs(p).map_err(|e| Error::io("statvfs", p, e.into()))
}

/// Sorted one-letter folder names under `mnt`. A missing `mnt` (no Windows drives, not WSL) is no drive; any other error is raised.
fn mnt_drives(mnt: &Path) -> Result<Vec<String>> {
    let rd = match std::fs::read_dir(mnt) {
        Ok(rd) => rd,
        // fallback: no /mnt folder means this machine has no Windows drives to check
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read_dir", mnt, e)),
    };
    let mut names = Vec::new();
    for e in rd {
        let n = e.map_err(|e| Error::io("read_dir", mnt, e))?.file_name().to_string_lossy().into_owned();
        if n.len() == 1 && n.as_bytes()[0].is_ascii_lowercase() {
            names.push(n);
        }
    }
    names.sort();
    Ok(names)
}

/// Read the Windows drives under `/mnt`, the root file system and the WSL disk image.
pub fn read_disks(cfg: &Config) -> Result<Disks> {
    let mut volumes = Vec::new();
    let mut unreadable = Vec::new();
    for n in mnt_drives(Path::new("/mnt"))? {
        let name = format!("{}:", n.to_uppercase());
        match rustix::fs::statvfs(Path::new("/mnt").join(&n)) {
            Ok(s) if s.f_blocks > 0 => volumes.push(Volume { name, total: s.f_blocks * s.f_frsize, free: s.f_bavail * s.f_frsize }),
            Ok(_) => unreadable.push((name, "it reports no blocks".to_string())),
            Err(e) => unreadable.push((name, format!("statvfs failed: {e}"))),
        }
    }
    let s = statvfs(Path::new("/"))?;
    let (found, image_problems) = wsl_image(cfg, Path::new("/mnt"));
    let (image, image_drive, image_path) = match found {
        Some((p, size)) => (Some(size), p.components().nth(2).map(|c| format!("{}:", c.as_os_str().to_string_lossy().to_uppercase())), Some(p)),
        None => (None, None, None),
    };
    Ok(Disks {
        volumes,
        unreadable,
        image_problems,
        wsl: Wsl { used: (s.f_blocks - s.f_bfree) * s.f_frsize, total: s.f_blocks * s.f_frsize, free: s.f_bavail * s.f_frsize, image, image_drive, image_path },
    })
}

/// The WSL disk image: `wsl_vhdx` of the config, else the first `ext4.vhdx` under `<mnt>/*/Users`. A folder or file that cannot be read
/// is returned with its cause (never dropped, never a failure of the whole reading): the search goes on past it.
/// The image (path, size) if found, and what could not be read on the way (path, cause).
pub(crate) type ImageSearch = (Option<(PathBuf, u64)>, Vec<(String, String)>);

pub(crate) fn wsl_image(cfg: &Config, mnt: &Path) -> ImageSearch {
    let mut problems: Vec<(String, String)> = Vec::new();
    if let Some(p) = &cfg.wsl_vhdx {
        return match std::fs::metadata(p) {
            Ok(md) => (Some((p.clone(), md.len())), problems),
            Err(e) => {
                problems.push((p.display().to_string(), Error::io("stat", p, e).to_string()));
                (None, problems)
            }
        };
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let mut dirs = |p: &Path| -> Vec<PathBuf> {
        let rd = match std::fs::read_dir(p) {
            Ok(rd) => rd,
            // fallback: a folder that is absent, or a file where a folder was looked for (`Users/desktop.ini`), has no entries
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Vec::new(),
            Err(e) => {
                problems.push((p.display().to_string(), Error::io("read_dir", p, e).to_string()));
                return Vec::new();
            }
        };
        let mut v = Vec::new();
        for e in rd {
            match e {
                Ok(e) => v.push(e.path()),
                Err(e) => problems.push((p.display().to_string(), Error::io("read_dir", p, e).to_string())),
            }
        }
        v.sort();
        v
    };
    let drives: Vec<PathBuf> = dirs(mnt).into_iter().filter(|d| d.file_name().is_some_and(|n| n.len() == 1)).collect();
    for drive in &drives {
        for user in dirs(&drive.join("Users")) {
            for sub in dirs(&user.join("AppData/Local/wsl")) {
                found.push(sub.join("ext4.vhdx"));
            }
        }
    }
    for drive in &drives {
        for user in dirs(&drive.join("Users")) {
            for pkg in dirs(&user.join("AppData/Local/Packages")) {
                found.push(pkg.join("LocalState/ext4.vhdx"));
            }
        }
    }
    for p in found {
        match std::fs::metadata(&p) {
            Ok(m) => return (Some((p, m.len())), problems),
            // fallback: a candidate path that is absent is not the disk image; the next candidate is tried
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => problems.push((p.display().to_string(), Error::io("stat", &p, e).to_string())),
        }
    }
    (None, problems)
}

/// Plain-English warning if writing the job's `--disk` would leave too little space (the margin above, or `floor` if that is
/// more, unless the job has `--force-disk`); None if it fits or there is no `--disk`.
pub fn disk_problem(rec: &JobRecord, disks: &Disks, floor: DiskFloor) -> Option<String> {
    let need = rec.f64("disk").filter(|n| *n != 0.0)?;
    // fallback: a record with no cwd shows an empty cwd, as Python
    let path = rec.str("out").filter(|p| !p.is_empty()).or_else(|| rec.str("cwd")).unwrap_or("");
    let drive = path.strip_prefix("/mnt/").and_then(|r| {
        let b = r.as_bytes();
        (!b.is_empty() && b[0].is_ascii_lowercase() && (b.len() == 1 || b[1] == b'/')).then(|| format!("{}:", (b[0] as char).to_ascii_uppercase()))
    });
    let (usable, total, where_): (f64, f64, String) = if let Some(d) = drive {
        let Some(vol) = disks.volumes.iter().find(|v| v.name == d) else {
            return Some(match disks.unreadable.iter().find(|(n, _)| *n == d) {
                Some((_, why)) => format!("the free space of drive {d} cannot be read ({why}), so --disk cannot be checked"),
                None => format!("drive {d} is not mounted, so --disk cannot be checked"),
            });
        };
        (vol.free as f64, vol.total as f64, format!("drive {}", vol.name))
    } else {
        let w = &disks.wsl;
        let mut usable = w.free as f64;
        if let (Some(img), Some(dn)) = (w.image, &w.image_drive) {
            let Some(vol) = disks.volumes.iter().find(|v| &v.name == dn) else {
                return Some(format!("the disk image of the WSL disk is on drive {dn}, whose free space cannot be read, so --disk cannot be checked"));
            };
            // the image can only grow into what its Windows drive still has free
            usable = usable.min(vol.free as f64 + img as f64 - w.used as f64);
        }
        (usable, w.total as f64, "the WSL disk".into())
    };
    let floor = if rec.bool(diskfloor::FORCE_KEY) == Some(true) || diskfloor::on_machine(rec) { 0 } else { floor.bytes() };
    let margin = DISK_MARGIN_MIN.max(DISK_MARGIN_FRAC * total).max(floor as f64);
    if usable - need < margin {
        return Some(format!(
            "{} of output on {where_} would leave {} free, and at least {} must stay free ({} is usable now)",
            fmt_bytes(Some(need)),
            fmt_bytes(Some((usable - need).max(0.0))),
            fmt_bytes(Some(margin)),
            fmt_bytes(Some(usable.max(0.0)))
        ));
    }
    None
}

fn pixi_manifest() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // Python: `\bpixi\s+run\b[^|;&\n]*?--manifest-path(?:=|\s+)(["']?)([^\s"']+)\1`; Rust has no back-reference, so the three
    // quote forms are alternatives.
    R.get_or_init(|| Regex::new(r#"\bpixi\s+run\b[^|;&\n]*?--manifest-path(?:=|\s+)(?:"([^\s"']+)"|'([^\s"']+)'|([^\s"']+))"#).expect("fixed pattern"))
}

/// `os.path.expandvars(os.path.expanduser(p))`: `~` and `$NAME` / `${NAME}` of names that are set; others stay.
pub fn expand(p: &str, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> String {
    let p = if p == "~" {
        home.display().to_string()
    } else if let Some(r) = p.strip_prefix("~/") {
        format!("{}/{r}", home.display())
    } else {
        p.to_string()
    };
    let mut out = String::new();
    let cs: Vec<char> = p.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '$' {
            let (name, end) = if cs.get(i + 1) == Some(&'{') {
                match cs[i + 2..].iter().position(|c| *c == '}') {
                    Some(k) => (cs[i + 2..i + 2 + k].iter().collect::<String>(), i + 3 + k),
                    None => (String::new(), i),
                }
            } else {
                let n: String = cs[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
                let l = n.chars().count();
                (n, i + 1 + l)
            };
            // fallback: an unset variable stays as typed, as Python expandvars
            if let Some(v) = (!name.is_empty()).then(|| env(&name)).flatten() {
                out.push_str(&v);
                i = end;
                continue;
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

/// Plain-English reason the job cannot start now, or None. Cheap, and only for things that are certainly wrong.
pub fn preflight(state: &State, be: &dyn Backend, rec: &JobRecord, disks: Option<&Disks>, floor: DiskFloor, home: &Path, rule: memcheck::SizeRule) -> Result<Option<String>> {
    // fallback: a record with no cwd shows an empty cwd, as Python
    let cwd = rec.str("cwd").unwrap_or("");
    if cwd.is_empty() || !Path::new(cwd).is_dir() {
        return Ok(Some(format!("the working directory {} does not exist", if cwd.is_empty() { "None" } else { cwd })));
    }
    // fallback: a record with no command shows an empty command, as Python
    if let Some(c) = pixi_manifest().captures(rec.str("cmd").unwrap_or("")) {
        // fallback: no pixi capture group matched: no environment name
        let raw = (1..=3).find_map(|i| c.get(i)).map(|m| m.as_str()).unwrap_or("");
        let p = expand(raw, home, &crate::core::config::real_env);
        if !p.contains('$') {
            let full = if Path::new(&p).is_absolute() { PathBuf::from(&p) } else { Path::new(cwd).join(&p) };
            if !full.exists() {
                return Ok(Some(format!("the pixi manifest {raw} does not exist")));
            }
        }
    }
    let jobs = super::jobscan::runner_jobs(state, Some(rec))?.jobs;
    let r = memcheck::reading(be, &jobs)?;
    if let Some(why) = memcheck::never(&r, rec, &memcheck::need(rec, &jobs, rule, r.ceiling())) {
        return Ok(Some(why));
    }
    Ok(disks.and_then(|d| disk_problem(rec, d, floor)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    const DEF: DiskFloor = DiskFloor::DEFAULT;

    fn disks() -> Disks {
        let g = 1u64 << 30;
        Disks {
            volumes: vec![Volume { name: "E:".into(), total: 500 * g, free: 100 * g }, Volume { name: "D:".into(), total: 1000 * g, free: 20 * g }],
            unreadable: vec![("F:".into(), "statvfs failed: test".into())],
            image_problems: vec![],
            wsl: Wsl { used: 200 * g, total: 1000 * g, free: 700 * g, image: Some(250 * g), image_drive: Some("E:".into()), image_path: None },
        }
    }

    #[test]
    fn disk_on_a_windows_drive() {
        let g = 1u64 << 30;
        let ok = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/mnt/e/x"}}"#, 10 * g));
        assert_eq!(disk_problem(&ok, &disks(), DEF), None); // 100 - 10 = 90 GB >= margin max(15, 25)
        let bad = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/mnt/d/x"}}"#, 10 * g));
        // D: free 20 GB, need 10 -> 10 GB left; margin max(15 GB, 5 % of 1000 GB = 50 GB)
        assert_eq!(
            disk_problem(&bad, &disks(), DEF).unwrap(),
            "10.0G of output on drive D: would leave 10.0G free, and at least 50.0G must stay free (20.0G is usable now)"
        );
        let unknown = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/mnt/z/x"}}"#, 10 * g));
        assert_eq!(disk_problem(&unknown, &disks(), DEF).unwrap(), "drive Z: is not mounted, so --disk cannot be checked");
        let unread = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/mnt/f/x"}}"#, 10 * g));
        assert_eq!(disk_problem(&unread, &disks(), DEF).unwrap(), "the free space of drive F: cannot be read (statvfs failed: test), so --disk cannot be checked");
        assert_eq!(disk_problem(&j(r#"{"id":"a","state":"held","cwd":"/mnt/d/x"}"#), &disks(), DEF), None); // no --disk
    }

    #[test]
    fn disk_on_the_wsl_disk_is_capped_by_the_image_drive() {
        let g = 1u64 << 30;
        // image can grow by E: free (100) + image (250) - used (200) = 150 GB < ext4's own 700 GB free
        let need = |n: u64| j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/data/u/p","out":"/data/u/p/o"}}"#, n * g));
        assert_eq!(disk_problem(&need(100), &disks(), DEF), None); // 150 - 100 = 50 >= 50 (5 % of 1000)
        let w = disk_problem(&need(120), &disks(), DEF).unwrap();
        assert_eq!(w, "120.0G of output on the WSL disk would leave 30.0G free, and at least 50.0G must stay free (150.0G is usable now)");
    }

    #[test]
    fn a_floor_above_the_margin_counts_and_force_disk_takes_it_away() {
        // usable 150, need 100 -> 50 left: at the margin of 50 it passes, under a floor of 60 it does not
        let r = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/data/u/p"}}"#, 100u64 << 30));
        let floor = DiskFloor::parse("60G").unwrap();
        assert_eq!(disk_problem(&r, &disks(), floor).unwrap(), "100.0G of output on the WSL disk would leave 50.0G free, and at least 60.0G must stay free (150.0G is usable now)");
        let forced = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/data/u/p","force_disk":true}}"#, 100u64 << 30));
        assert_eq!(disk_problem(&forced, &disks(), floor), None);
        // the output of a job on another machine is not on these disks
        let on = j(&format!(r#"{{"id":"a","state":"held","disk":{},"cwd":"/data/u/p","on":"node1"}}"#, 100u64 << 30));
        assert_eq!(disk_problem(&on, &disks(), floor), None);
    }

    #[test]
    fn disk_on_the_wsl_disk_refuses_when_the_image_drive_is_unreadable() {
        let mut d = disks();
        d.volumes.retain(|v| v.name != "E:");
        let r = j(r#"{"id":"a","state":"held","disk":1000,"cwd":"/data/u/p"}"#);
        assert!(disk_problem(&r, &d, DEF).unwrap().contains("drive E:"), "the cap from the image drive was skipped");
    }

    #[test]
    fn expand_vars_and_home() {
        let env = |n: &str| (n == "P").then(|| "/pp".to_string());
        let h = Path::new("/h");
        assert_eq!(expand("~/x", h, &env), "/h/x");
        assert_eq!(expand("$P/a/${P}b", h, &env), "/pp/a//ppb");
        assert_eq!(expand("$UNSET/a", h, &env), "$UNSET/a");
        assert_eq!(expand("/a$", h, &env), "/a$");
    }

    #[test]
    fn manifest_regex_forms() {
        let re = pixi_manifest();
        let cap = |s: &str| re.captures(s).map(|c| (1..=3).find_map(|i| c.get(i)).unwrap().as_str().to_string());
        assert_eq!(cap("pixi run --manifest-path ~/opt/g/pixi.toml app"), Some("~/opt/g/pixi.toml".into()));
        assert_eq!(cap("pixi run -e x --manifest-path=\"a b\" x"), None); // quote then a space: the path text cannot contain one
        assert_eq!(cap("pixi run --manifest-path 'm.toml' x"), Some("m.toml".into()));
        assert_eq!(cap("echo hi"), None);
        assert_eq!(cap("pixi run a | x --manifest-path q"), None); // pipe ends the search
    }

    #[test]
    fn a_drive_folder_that_cannot_be_read_is_named_and_the_search_for_the_image_goes_on() {
        // stage 5 merge review 2: the first unreadable AppData folder failed the whole disk reading, and so the whole status
        use std::os::unix::fs::PermissionsExt;
        let d = crate::core::testutil::scratch("wsl-image-bad");
        let (bad, good) = (d.join("c/Users/u1/AppData"), d.join("d/Users/u2/AppData/Local/wsl/x"));
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("ext4.vhdx"), vec![0u8; 7]).unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
        let cfg = Config::parse(None, "test", &|k| (k == "HOME").then(|| d.display().to_string())).unwrap();
        let (found, problems) = wsl_image(&cfg, &d);
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found, Some((good.join("ext4.vhdx"), 7)));
        // both searches (`wsl` and `Packages`) stopped at the same folder, and each says so
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().all(|(p, why)| p.contains("c/Users/u1/AppData/Local/") && why.contains("Permission denied")), "{problems:?}");
    }
}
