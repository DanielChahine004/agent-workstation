//! `state/` archived to `state-YYYYMMDD.tar.gz` (job.py `backup_state`, 15689): mode 600, one archive per day (a second run on
//! one day replaces the first), the newest `keep` archives kept.

use crate::core::{when, Error, Result};
use flate2::{write::GzEncoder, Compression};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Done {
    pub path: PathBuf,
    /// Files that vanished while the archive was being written (a job's temp file): left out, counted.
    pub vanished: usize,
}

/// Every path under `dir`, directories before their contents, names sorted. A path that vanishes during the walk is counted.
fn walk(dir: &Path, out: &mut Vec<PathBuf>, vanished: &mut usize) -> Result<()> {
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            *vanished += 1;
            return Ok(());
        }
        Err(e) => return Err(Error::io("read", dir, e)),
    };
    let mut names: Vec<PathBuf> = Vec::new();
    for e in rd {
        names.push(e.map_err(|e| Error::io("read", dir, e))?.path());
    }
    names.sort();
    for p in names {
        let is_dir = match fs::symlink_metadata(&p) {
            Ok(m) => m.is_dir(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *vanished += 1;
                continue;
            }
            Err(e) => return Err(Error::io("stat", &p, e)),
        };
        out.push(p.clone());
        if is_dir {
            walk(&p, out, vanished)?;
        }
    }
    Ok(())
}

pub fn backup_state(src: &Path, dest_dir: &Path, now: f64, keep: usize) -> Result<Done> {
    let src_name = src.file_name().and_then(|n| n.to_str()).ok_or_else(|| Error::Other(format!("backup: bad state folder {}", src.display())))?;
    crate::core::state::guard_write("back up to", dest_dir)?; // the preview writes nothing, whoever calls
    fs::metadata(src).map_err(|e| Error::io("read", src, e))?; // a missing state folder is an error, not an empty archive
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dest_dir).map_err(|e| Error::io("create", dest_dir, e))?;
    fs::set_permissions(dest_dir, fs::Permissions::from_mode(0o700)).map_err(|e| Error::io("chmod", dest_dir, e))?;
    let day = when::format_in(now, &when::local_zone(), "%Y%m%d")?;
    let final_path = dest_dir.join(format!("state-{day}.tar.gz"));
    let tmp = dest_dir.join(format!(".state-{day}.tar.gz.tmp"));
    let mut files = Vec::new();
    let mut vanished = 0;
    walk(src, &mut files, &mut vanished)?;
    let raw = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).map_err(|e| Error::io("create", &tmp, e))?;
    let mut tar = tar::Builder::new(GzEncoder::new(raw, Compression::default()));
    tar.follow_symlinks(false);
    for p in &files {
        let rel = p.strip_prefix(src).expect("walked under src");
        match tar.append_path_with_name(p, Path::new(src_name).join(rel)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished += 1,
            Err(e) => {
                // fallback: cleanup of a temp file after a failed write; the write error is returned
                let _ = crate::core::state::remove_file(&tmp);
                return Err(Error::io("archive", p, e));
            }
        }
    }
    tar.into_inner().and_then(|g| g.finish()).map_err(|e| Error::io("finish", &tmp, e))?.sync_all().map_err(|e| Error::io("sync", &tmp, e))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| Error::io("chmod", &tmp, e))?;
    crate::core::state::rename(&tmp, &final_path)?;
    let mut all: Vec<PathBuf> = Vec::new();
    for e in fs::read_dir(dest_dir).map_err(|e| Error::io("read", dest_dir, e))? {
        let p = e.map_err(|e| Error::io("read", dest_dir, e))?.path();
        if p.file_name().and_then(|n| n.to_str()).is_some_and(is_archive_name) {
            all.push(p);
        }
    }
    all.sort();
    for old in all.iter().take(all.len().saturating_sub(keep)) {
        crate::core::state::remove_file(old)?;
    }
    Ok(Done { path: final_path, vanished })
}

/// `state-` + 8 digits + `.tar.gz`
fn is_archive_name(n: &str) -> bool {
    n.strip_prefix("state-").and_then(|r| r.strip_suffix(".tar.gz")).is_some_and(|d| d.len() == 8 && d.bytes().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn archives_the_tree_keeps_the_newest_and_sets_the_modes() {
        let root = crate::core::testutil::scratch("backup_unit");
        let _ = fs::remove_dir_all(&root);
        let src = root.join("state");
        fs::create_dir_all(src.join("jobs")).unwrap();
        fs::write(src.join("jobs/a.json"), b"{\"id\":\"a\"}").unwrap();
        fs::write(src.join("db.lock"), b"").unwrap();
        let dest = root.join("backups");
        fs::create_dir_all(&dest).unwrap();
        for d in ["20200101", "20200102", "20200103"] {
            fs::write(dest.join(format!("state-{d}.tar.gz")), b"x").unwrap();
        }
        fs::write(dest.join("notes.txt"), b"not an archive").unwrap();
        let done = backup_state(&src, &dest, when::now(), 2).unwrap();
        assert_eq!(done.vanished, 0);
        assert_eq!(fs::metadata(&done.path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o700);
        let mut names: Vec<String> = fs::read_dir(&dest).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names.len(), 3); // the new archive, the newest old one, notes.txt
        assert!(names.contains(&"notes.txt".to_string()) && names.contains(&"state-20200103.tar.gz".to_string()));
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&done.path).unwrap()));
        let mut got = std::collections::BTreeMap::new();
        for e in ar.entries().unwrap() {
            let mut e = e.unwrap();
            let mut body = String::new();
            e.read_to_string(&mut body).unwrap();
            got.insert(e.path().unwrap().display().to_string(), body);
        }
        assert_eq!(got.keys().cloned().collect::<Vec<_>>(), ["state/db.lock", "state/jobs", "state/jobs/a.json"]);
        assert_eq!(got["state/jobs/a.json"], "{\"id\":\"a\"}");
        // a second run on the same day replaces the first
        backup_state(&src, &dest, when::now(), 2).unwrap();
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 3);
    }

    #[test]
    fn a_missing_state_folder_is_an_error() {
        let root = crate::core::testutil::scratch("backup_unit_missing");
        let _ = fs::remove_dir_all(&root);
        assert!(backup_state(&root.join("nope"), &root.join("b"), when::now(), 2).is_err());
    }

    #[test]
    fn archive_names() {
        assert!(is_archive_name("state-20261217.tar.gz"));
        assert!(!is_archive_name("state-2026121.tar.gz") && !is_archive_name("state-20261217.tar") && !is_archive_name(".state-20261217.tar.gz.tmp"));
    }
}
