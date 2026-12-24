//! What a deletion deletes, worked out from the disk and never from the agent's words: for `rm` and `git clean`. Any other command has no
//! list, and the card says so.

use super::rules::{git, hidden_text, joined, protected_tree};
use super::{refuse, CardError};
use crate::gocard::sha256;
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const FILES_MAX: usize = 200_000;
const GROUPS: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub dir: bool,
    /// Space on the disk, bytes.
    pub bytes: u64,
    /// Length and last change: the pair that tells a changed file.
    pub len: u64,
    pub mtime_ns: i128,
}

/// The files and folders a command deletes, in path order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Deletion {
    pub entries: Vec<Entry>,
}

impl Deletion {
    pub fn files(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| !e.dir)
    }

    pub fn bytes(&self) -> u64 {
        self.files().map(|e| e.bytes).sum()
    }

    /// Changes when a listed file changes, goes, or a new one comes.
    pub fn hash(&self) -> String {
        let mut s = String::new();
        for e in &self.entries {
            // a folder's own time changes with its content, which is listed
            let (len, t) = if e.dir { (0, 0) } else { (e.len, e.mtime_ns) };
            s.push_str(&format!("{}\0{}\0{len}\0{t}\n", e.path.display(), e.dir));
        }
        sha256::hex(s.as_bytes())
    }

    /// Listed files that are still there, with any whose absence cannot be shown.
    pub fn left(&self) -> usize {
        self.files().filter(|e| !matches!(e.path.symlink_metadata(), Err(x) if x.kind() == std::io::ErrorKind::NotFound)).count()
    }

    /// What the card shows: count, size, and size by the first folder below what they share.
    pub fn summary(&self) -> Value {
        let files: Vec<&Entry> = self.files().collect();
        let mut base: Vec<_> = files.first().and_then(|e| e.path.parent()).map(|p| p.components().collect()).unwrap_or_default(); // fallback: no files share no folder
        for e in &files {
            let up = e.path.parent().expect("a listed file has a folder");
            let same = base.iter().zip(up.components()).take_while(|(a, b)| **a == *b).count();
            base.truncate(same);
        }
        let base: PathBuf = base.iter().collect();
        let mut groups: Vec<(String, u64)> = vec![];
        for e in &files {
            let rest = e.path.strip_prefix(&base).expect("base is shared");
            let name = rest.components().next().expect("a file lies below the shared folder").as_os_str().to_string_lossy().into_owned();
            match groups.iter_mut().find(|g| g.0 == name) {
                Some(g) => g.1 += e.bytes,
                None => groups.push((name, e.bytes)),
            }
        }
        groups.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        if groups.len() > GROUPS + 1 {
            let rest = groups.split_off(GROUPS);
            groups.push((format!("{} others", rest.len()), rest.iter().map(|g| g.1).sum()));
        }
        json!({"kind": "delete", "files": files.len(), "bytes": self.bytes(), "base": base.display().to_string(), "groups": groups, "hash": self.hash()})
    }
}

fn walk(p: &Path, dev: Option<u64>, state_dir: &Path, out: &mut Vec<Entry>) -> Result<(), CardError> {
    let bad = |e: std::io::Error| CardError::new(400, format!("cannot read {}: {e}", p.display()));
    let m = p.symlink_metadata().map_err(bad)?;
    if let Some(w) = protected_tree(p, state_dir) {
        return refuse(400, format!("nothing may be deleted there: {w}"));
    }
    if p.to_str().is_none_or(hidden_text) {
        return refuse(400, format!("the name {:?} holds hidden characters, so the card could not show it truly", p));
    }
    let dev = dev.unwrap_or(m.dev()); // fallback: the first folder sets the drive the rest must share
    if m.dev() != dev {
        return refuse(400, format!("{} is another drive mounted inside the folder", p.display()));
    }
    if out.len() >= FILES_MAX {
        return refuse(400, format!("more than {FILES_MAX} files: split the deletion"));
    }
    out.push(Entry { path: p.into(), dir: m.is_dir(), bytes: m.blocks() * 512, len: m.len(), mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()) });
    if m.is_dir() {
        let mut names = std::fs::read_dir(p).map_err(bad)?.map(|e| e.map(|e| e.path())).collect::<Result<Vec<_>, _>>().map_err(bad)?;
        names.sort();
        for n in names {
            walk(&n, Some(dev), state_dir, out)?;
        }
    }
    Ok(())
}

/// Folders no card deletes whole: the system's, a drive or a Windows home, and `keep` (the home folder, the project roots) with all above them.
fn too_big(p: &Path, keep: &[PathBuf]) -> Option<String> {
    let parts: Vec<String> = p.components().skip(1).map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    let part = |i: usize| parts.get(i).map_or("", String::as_str); // fallback: a shorter path has no such part
    let system = ["bin", "boot", "dev", "etc", "lib", "lib32", "lib64", "nix", "proc", "run", "sbin", "sys", "usr", "system", "library", "applications"].contains(&part(0));
    let drive = (matches!(part(0), "mnt" | "media" | "volumes") && parts.len() <= 2) || (part(0) == "mnt" && part(2) == "users" && parts.len() <= 4);
    if parts.len() < 2 || system || drive {
        return Some(format!("{} is a system folder, a drive or a home folder", p.display()));
    }
    // both spellings, since a kept folder may be reached through a link
    keep.iter().find(|k| k.starts_with(p) || k.canonicalize().is_ok_and(|k| k.starts_with(p))).map(|k| format!("{} holds {} whole", p.display(), k.display()))
}

/// The options of a short cluster (`-rf`), each one of `known`.
fn short(a: &str, known: &str) -> Option<Vec<char>> {
    let c = a.strip_prefix('-').filter(|c| !c.is_empty() && !c.starts_with('-'))?;
    c.chars().all(|x| known.contains(x)).then(|| c.chars().collect())
}

/// The deletion of `cmd` when it is an `rm` or a `git clean`, else None.
pub fn of(cmd: &[String], program: &Path, dir: &Path, keep: &[PathBuf], state_dir: &Path) -> Result<Option<Deletion>, CardError> {
    let word = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(); // fallback: a program path always has a last part
    let roots: Vec<PathBuf> = match (word.as_str(), cmd.get(1).map(String::as_str)) {
        ("rm", _) => rm_roots(&cmd[1..], dir)?,
        ("git", Some("clean")) => clean_roots(&cmd[2..], dir)?,
        ("rmdir" | "unlink" | "shred" | "truncate", _) => return refuse(400, format!("use rm: the workstation can list what rm deletes, not what {word} does")),
        _ => return Ok(None),
    };
    let mut entries = vec![];
    for r in &roots {
        // the folder is followed, the last part is not: rm removes a link, never what it points to
        let (Some(up), Some(name)) = (r.parent(), r.file_name()) else { return refuse(400, format!("{} cannot be deleted from a card", r.display())) };
        let real = up.canonicalize().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", up.display())))?.join(name);
        if let Some(w) = too_big(&real, keep) {
            return refuse(400, w);
        }
        walk(&real, None, state_dir, &mut entries)?;
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries.dedup_by(|a, b| a.path == b.path);
    if entries.is_empty() {
        return refuse(400, "the command would delete nothing");
    }
    Ok(Some(Deletion { entries }))
}

fn rm_roots(args: &[String], dir: &Path) -> Result<Vec<PathBuf>, CardError> {
    let (mut roots, mut plain, mut deep) = (vec![], false, false);
    for a in args {
        if !plain && a.starts_with('-') && a != "-" {
            match a.as_str() {
                "--" => plain = true,
                "--recursive" => deep = true,
                "--force" | "--verbose" | "--one-file-system" => {}
                a => match short(a, "rRfvd") {
                    Some(c) => deep = deep || c.iter().any(|x| "rR".contains(*x)),
                    None => return refuse(400, format!("rm {a} is not an option a card takes")),
                },
            }
            continue;
        }
        if a.ends_with('/') && joined(dir, a).is_symlink() {
            return refuse(400, format!("{a} is a link: name it without the last /, or name the folder it points to"));
        }
        roots.push(joined(dir, a));
    }
    if roots.is_empty() {
        return refuse(400, "rm names nothing to delete");
    }
    for r in &roots {
        let m = r.symlink_metadata().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", r.display())))?;
        if m.is_dir() && !deep {
            return refuse(400, format!("{} is a folder: rm needs -r", r.display()));
        }
    }
    Ok(roots)
}

fn clean_roots(args: &[String], dir: &Path) -> Result<Vec<PathBuf>, CardError> {
    let (mut list, mut plain, mut force) = (vec!["-c", "core.quotePath=false", "clean", "-n"], false, 0);
    let mut paths: Vec<&str> = vec![];
    for a in args {
        if !plain && a.starts_with('-') {
            match a.as_str() {
                "--" => plain = true,
                "--force" => force += 1,
                a => match short(a, "fdxX") {
                    Some(c) => {
                        force += c.iter().filter(|x| **x == 'f').count();
                        for x in c {
                            match x {
                                'd' => list.push("-d"),
                                'x' => list.push("-x"),
                                'X' => list.push("-X"),
                                _ => {}
                            }
                        }
                    }
                    None => return refuse(400, format!("git clean {a} is not an option a card takes")),
                },
            }
        } else {
            paths.push(a);
        }
    }
    if force != 1 {
        return refuse(400, "git clean on a card needs -f once (twice would delete other repositories inside the folder)");
    }
    list.push("--");
    list.extend(paths);
    let mut out = vec![];
    for l in git(dir, &list)?.lines() {
        if let Some(p) = l.strip_prefix("Would remove ") {
            if p.starts_with('"') {
                return refuse(400, format!("the name {p} holds hidden characters, so the card could not show it truly"));
            }
            out.push(joined(dir, p));
        } else if !l.starts_with("Would skip repository ") {
            return refuse(500, format!("git clean printed a line this tool does not know: {l}"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_drives_homes_and_kept_folders_are_too_big() {
        let keep = [PathBuf::from("/home/u"), PathBuf::from("/data/projects")];
        for p in ["/", "/tmp", "/home", "/home/u", "/usr/share/x", "/mnt/c", "/mnt/c/Users", "/mnt/c/Users/Someone", "/data/projects", "/Volumes/Disk"] {
            assert!(too_big(Path::new(p), &keep).is_some(), "{p}");
        }
        for p in ["/tmp/x", "/home/u/Code/p/out", "/mnt/c/Users/Someone/Code/x", "/data/projects/p/out", "/opt/tool"] {
            assert_eq!(too_big(Path::new(p), &keep), None, "{p}");
        }
    }
}
