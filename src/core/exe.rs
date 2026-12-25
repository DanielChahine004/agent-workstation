//! Writing a file that is run right after. A process that opens a file for writing and forks on another thread lends the child
//! the write handle until the child's exec, and running the file in that moment fails with "Text file busy" (ETXTBSY).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `body` to `path` with `mode` so that it can be run at once: a child process does the writing, so no thread of this
/// process ever holds a write handle to the file, and none can lend one to another thread's child.
pub fn write_exe(path: &Path, body: impl AsRef<[u8]>, mode: u32) -> Result<(), String> {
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
