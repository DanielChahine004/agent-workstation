//! This program's own file, and writing a file that is run right after.
//!
//! An update replaces the installed `job` under processes that are running. Linux then reports such a process's own file as
//! "<path> (deleted)", which names nothing. So no other code asks the system for this program's path; it asks here, for one of
//! two different things:
//! * the path to run `job` again ([`to_run`], or [`installed`] where the run comes later and [`present`] checks then): the path
//!   the process was started from, where an update puts the new version;
//! * whether a file is the very one this process runs ([`is_running`]): after a replacement, the file at that path is not.
//!
//! Writing: a process that opens a file for writing and forks on another thread lends the child
//! the write handle until the child's exec, and running the file in that moment fails with "Text file busy" (ETXTBSY).

use super::{Error, Result};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

struct Started {
    path: PathBuf,
    /// Device and inode of the file this process runs.
    file: (u64, u64),
}

fn started() -> Result<&'static Started> {
    static STARTED: OnceLock<std::result::Result<Started, String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            let fail = |e: std::io::Error| format!("cannot find the running binary: {e}");
            let reported = std::env::current_exe().map_err(fail)?;
            // Linux: this link reaches the running file itself, also after it was removed or replaced
            let file = if cfg!(target_os = "linux") { PathBuf::from("/proc/self/exe") } else { reported.clone() };
            let m = std::fs::metadata(&file).map_err(fail)?;
            Ok(Started { path: without_deleted(reported), file: (m.dev(), m.ino()) })
        })
        .as_ref()
        .map_err(|e| Error::Other(e.clone()))
}

/// The path as it was before Linux marked its file as gone.
fn without_deleted(p: PathBuf) -> PathBuf {
    let mut bytes = p.into_os_string().into_vec();
    if bytes.ends_with(b" (deleted)") {
        bytes.truncate(bytes.len() - b" (deleted)".len());
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))
}

/// Look up this program's file now, before an update can replace it. `main` calls it first.
pub fn remember() {
    let _ = started(); // fallback: none, a failure is kept and returned by whoever needs the path
}

/// The path this process was started from, not checked: the file there may be a newer version, or gone.
pub fn installed() -> Result<PathBuf> {
    Ok(started()?.path.clone())
}

/// An error naming the path when no file is at it.
pub fn present(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Other(format!("the job binary {} was removed: install it again", path.display()))),
        Err(e) => Err(Error::io("read", path, e)),
    }
}

/// The path to run now to run `job` again.
pub fn to_run() -> Result<PathBuf> {
    let p = installed()?;
    present(&p)?;
    Ok(p)
}

/// Whether `path` (links followed) is the file this process runs. No file there: it is not.
pub fn is_running(path: &Path) -> Result<bool> {
    let mine = started()?.file;
    match std::fs::metadata(path) {
        Ok(m) => Ok((m.dev(), m.ino()) == mine),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io("read", path, e)),
    }
}

/// Write `body` to `path` with `mode` so that it can be run at once: a child process does the writing, so no thread of this
/// process ever holds a write handle to the file, and none can lend one to another thread's child.
pub fn write_exe(path: &Path, body: impl AsRef<[u8]>, mode: u32) -> std::result::Result<(), String> {
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod "$2" "$1""#, "sh"])
        .arg(path)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(fail)?;
    // a child that cannot open the file ends without reading, so a write error here is told after its own message
    let fed = child.stdin.take().expect("stdin was piped").write_all(body.as_ref());
    let out = child.wait_with_output().map_err(fail)?;
    if !out.status.success() {
        return Err(format!("cannot write {}: {}: {}", path.display(), out.status, String::from_utf8_lossy(&out.stderr).trim()));
    }
    fed.map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linuxs_deleted_mark_is_not_part_of_the_path() {
        assert_eq!(without_deleted("/a b/job (deleted)".into()), PathBuf::from("/a b/job"));
        assert_eq!(without_deleted("/a/job".into()), PathBuf::from("/a/job"));
    }

    #[test]
    fn a_copy_of_the_running_file_is_not_the_running_file() {
        let me = installed().unwrap();
        let copy = crate::core::testutil::scratch("is_running").join("copy");
        std::fs::copy(&me, &copy).unwrap();
        assert!(is_running(&me).unwrap());
        assert!(!is_running(&copy).unwrap() && !is_running(Path::new("/no/such/file")).unwrap());
    }

    #[test]
    fn a_script_runs_at_once_while_other_threads_start_processes() {
        let d = crate::core::testutil::scratch("write_exe");
        std::thread::scope(|s| {
            for t in 0..16 {
                let d = &d;
                s.spawn(move || {
                    for i in 0..100 {
                        let p = d.join(format!("s{t}-{i}"));
                        write_exe(&p, format!("#!/bin/sh\necho {t}-{i}\n"), 0o755).unwrap();
                        let o = std::process::Command::new(&p).output().unwrap_or_else(|e| panic!("{}: {e}", p.display()));
                        assert_eq!(String::from_utf8_lossy(&o.stdout), format!("{t}-{i}\n"));
                    }
                });
            }
        });
    }
}
