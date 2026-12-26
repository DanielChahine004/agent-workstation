//! What a deletion deletes: listed from the disk, never from the agent's words, and then deleted from that list by the workstation itself.
//! Neither `rm` nor `git clean` runs, so nothing can go that the card did not list, however those programs would read the command.

use super::rules::{git, guard, hidden_text, Age, Fixtures, Form, Guard};
use super::{refuse, CardError};
use crate::gocard::sha256;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The most files and folders one card deletes: as many as its list shows.
pub const FILES_MAX: usize = 20_000;
/// The most files and folders an age-based deletion looks at to find the old ones.
pub const LOOKED_MAX: usize = 500_000;
const GROUPS: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub dir: bool,
    /// Space its deletion frees, bytes: 0 for a file that has another name outside the list.
    pub bytes: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    /// Device and number: the file itself, whatever its name.
    ino: (u64, u64),
    links: u64,
    /// A plain file: neither a folder nor a link nor a device.
    plain: bool,
    atime: i64,
}

impl Entry {
    fn of(p: &Path) -> std::io::Result<Entry> {
        let m = p.symlink_metadata()?;
        Ok(Entry { path: p.into(), dir: m.is_dir(), bytes: m.blocks() * 512, len: m.len(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()), ino: (m.dev(), m.ino()), links: m.nlink(), plain: m.is_file(), atime: m.atime() })
    }

    /// Whether `find -type f -mtime +N [-atime +N]` matches it at `now`: a plain file whose age, cut to whole days, is more than N.
    fn older(&self, age: Age, now: i64) -> bool {
        let over = |t: i64, d: super::rules::Days| (now - t).div_euclid(86_400) > i64::from(d.0);
        self.plain && over(self.mtime.0, age.changed) && age.read.is_none_or(|d| over(self.atime, d))
    }

    /// The same file, unchanged. A folder may have lost what was listed in it; a file with several names changes its ctime when one goes.
    fn same(&self, now: &Entry) -> bool {
        let file = self.len == now.len && self.mtime == now.mtime && (self.links > 1 || self.ctime == now.ctime);
        self.ino == now.ino && self.dir == now.dir && (self.dir || file)
    }
}

/// The files and folders a command deletes, in path order: a folder comes before what it holds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Deletion {
    pub entries: Vec<Entry>,
    /// The frozen folders that hold a listed entry, in path order; empty for a normal deletion.
    pub frozen: Vec<FrozenFolder>,
}

/// A frozen folder a deletion touches, measured whole (not only what goes).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrozenFolder {
    pub path: PathBuf,
    /// The sum of the lengths of everything in it that is not a folder.
    pub bytes: u64,
    pub files: u64,
}

impl FrozenFolder {
    fn measure(root: &Path) -> Result<FrozenFolder, CardError> {
        let mut out = FrozenFolder { path: root.into(), bytes: 0, files: 0 };
        let mut todo = vec![root.to_path_buf()];
        let mut looked = 0usize;
        while let Some(p) = todo.pop() {
            let bad = |e: std::io::Error| CardError::new(400, format!("cannot measure the frozen folder {}: {}: {e}", root.display(), p.display()));
            looked += 1;
            if looked + todo.len() > LOOKED_MAX {
                return refuse(400, format!("the frozen folder {} holds more than {LOOKED_MAX} files and folders, too many to measure", root.display()));
            }
            let m = p.symlink_metadata().map_err(bad)?;
            if m.is_dir() {
                for n in std::fs::read_dir(&p).map_err(bad)? {
                    todo.push(n.map_err(bad)?.path());
                }
            } else {
                out.files += 1;
                out.bytes += m.len();
            }
        }
        Ok(out)
    }
}

/// How a deletion went.
pub struct Removed {
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
    pub problems: Vec<String>,
    /// What went, in the order it went.
    pub gone: Vec<PathBuf>,
}

impl Deletion {
    pub fn files(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| !e.dir)
    }

    /// Folders that hold no listed file: a file's path does not tell that they go.
    pub fn empties(&self) -> Vec<&Entry> {
        let mut holds: std::collections::HashSet<&Path> = Default::default();
        for f in self.files() {
            let mut up = f.path.parent();
            while let Some(p) = up.filter(|p| holds.insert(p)) {
                up = p.parent();
            }
        }
        self.entries.iter().filter(|e| e.dir && !holds.contains(e.path.as_path())).collect()
    }

    pub fn bytes(&self) -> u64 {
        self.files().map(|e| e.bytes).sum()
    }

    /// Changes when a listed file changes, goes or is replaced, or a new one comes.
    pub fn hash(&self) -> String {
        let mut s = String::new();
        for e in &self.entries {
            // a folder's own times change with its content, which is listed
            let file = if e.dir { None } else { Some((e.len, e.mtime, e.ctime)) };
            s.push_str(&format!("{}\0{:?}\0{file:?}\n", e.path.display(), e.ino));
        }
        sha256::hex(s.as_bytes())
    }

    /// Delete the listed entries, the deepest first, each only if it is still the file that was listed. A folder goes only when it is empty.
    pub fn remove(&self) -> Removed {
        let mut out = Removed { files: 0, folders: 0, bytes: 0, problems: vec![], gone: vec![] };
        for e in self.entries.iter().rev() {
            let up = e.path.parent().expect("a listed entry has a folder");
            let done = match (up.canonicalize(), Entry::of(&e.path)) {
                (Ok(u), _) if u != up => Err("its folder was replaced by a link".to_string()),
                (Ok(_), Ok(now)) if e.same(&now) => if e.dir { std::fs::remove_dir(&e.path) } else { std::fs::remove_file(&e.path) }.map_err(|x| x.to_string()),
                (Ok(_), Ok(_)) => Err("it changed".to_string()),
                (Err(x), _) | (_, Err(x)) => Err(x.to_string()),
            };
            // fallback: not a default: only a path that really went is listed as gone
            if done.is_ok() {
                out.gone.push(e.path.clone());
            }
            match done {
                Ok(()) if e.dir => out.folders += 1,
                Ok(()) => {
                    out.files += 1;
                    out.bytes += e.bytes;
                }
                Err(w) => out.problems.push(format!("{}: {w}", e.path.display())),
            }
        }
        out
    }

    /// What the card shows: count, size, and size by the first folder below what they share.
    pub fn summary(&self) -> Value {
        let files: Vec<&Entry> = self.files().collect();
        let mut base: Vec<_> = files.first().or(self.entries.first().as_ref()).and_then(|e| e.path.parent()).map(|p| p.components().collect()).expect("a deletion lists something in a folder");
        for e in &files {
            let up = e.path.parent().expect("a listed file has a folder");
            let same = base.iter().zip(up.components()).take_while(|(a, b)| **a == *b).count();
            base.truncate(same);
        }
        let base: PathBuf = base.iter().collect();
        let mut by: HashMap<String, u64> = HashMap::new();
        for e in &files {
            let rest = e.path.strip_prefix(&base).expect("base is shared");
            let name = rest.components().next().expect("a file lies below the shared folder").as_os_str().to_string_lossy().into_owned();
            *by.entry(name).or_default() += e.bytes;
        }
        let mut groups: Vec<(String, u64)> = by.into_iter().collect();
        groups.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        if groups.len() > GROUPS + 1 {
            let rest = groups.split_off(GROUPS);
            groups.push((format!("{} others", rest.len()), rest.iter().map(|g| g.1).sum()));
        }
        json!({"kind": "delete", "files": files.len(), "empty": self.empties().len(), "bytes": self.bytes(), "base": base.display().to_string(), "groups": groups, "hash": self.hash()})
    }
}

/// A folder that is a git repository's own data, whatever its name.
fn is_repository(p: &Path) -> bool {
    // fallback: a name that is not there means it is no repository
    ["HEAD", "objects", "refs"].iter().all(|n| p.join(n).symlink_metadata().is_ok())
}

/// What a walk lists.
#[derive(Clone, Copy)]
struct Take {
    fixtures: Fixtures,
    /// Only plain files this old, as of the given time; None: everything, folders too.
    older: Option<(Age, i64)>,
}

/// List `root` and all below it; no link is followed. A list of its own, not a call per level: a deep folder must not end the server's thread.
fn walk(root: &Path, own: &[PathBuf], take: Take, out: &mut Vec<Entry>) -> Result<(), CardError> {
    let mut todo = vec![root.to_path_buf()];
    let mut dev = None;
    let mut looked = 0usize;
    while let Some(p) = todo.pop() {
        let bad = |e: std::io::Error| CardError::new(400, format!("cannot read {}: {e}", p.display()));
        looked += 1;
        if take.older.is_some() && looked + todo.len() > LOOKED_MAX {
            return refuse(400, format!("the folder holds more than {LOOKED_MAX} files and folders: name a smaller one"));
        }
        if let Guard::Refused(w) = guard(&p, own, take.fixtures) {
            return refuse(400, format!("nothing may be deleted there: {w}"));
        }
        if p.to_str().is_none_or(hidden_text) {
            return refuse(400, format!("the name {p:?} holds hidden characters, so the card could not show it truly"));
        }
        let e = Entry::of(&p).map_err(bad)?;
        if *dev.get_or_insert(e.ino.0) != e.ino.0 {
            return refuse(400, format!("{} is another drive mounted inside the folder", p.display()));
        }
        if e.dir {
            if take.fixtures == Fixtures::Refused && is_repository(&p) {
                return refuse(400, format!("nothing may be deleted there: {} is a git repository", p.display()));
            }
            for n in std::fs::read_dir(&p).map_err(bad)? {
                todo.push(n.map_err(bad)?.path());
                if take.older.is_none() && out.len() + todo.len() >= FILES_MAX {
                    return refuse(400, format!("more than {FILES_MAX} files and folders: split the deletion"));
                }
            }
        }
        match take.older {
            None => out.push(e),
            Some((age, now)) if e.older(age, now) => {
                if out.len() >= FILES_MAX {
                    return refuse(400, format!("more than {FILES_MAX} files are that old: name a smaller folder or a greater age"));
                }
                out.push(e);
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Folders no card deletes whole or from: the system's, a drive or a Windows home; and `keep` (the home folder, the project roots) with all
/// above them.
fn too_big(p: &Path, keep: &[PathBuf]) -> Option<String> {
    let parts: Vec<String> = p.components().skip(1).map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    let part = |i: usize| parts.get(i).map_or("", String::as_str); // fallback: a shorter path has no such part
    let system = ["bin", "boot", "dev", "etc", "lib", "lib32", "lib64", "nix", "proc", "root", "run", "sbin", "sys", "usr", "system", "library", "applications"].contains(&part(0))
        || (part(0) == "var" && !["tmp", "folders"].contains(&part(1)))
        || (part(0) == "mnt" && (["windows", "programdata", "$recycle.bin", "system volume information"].contains(&part(2)) || part(2).starts_with("program files")));
    let drive = (matches!(part(0), "mnt" | "media" | "volumes") && parts.len() <= 2) || (part(0) == "mnt" && part(2) == "users" && parts.len() <= 4);
    if parts.len() < 2 || system || drive {
        return Some(format!("{} is a system folder, a drive or a home folder", p.display()));
    }
    // both spellings, since a kept folder may be reached through a link
    keep.iter().find(|k| k.starts_with(p) || k.canonicalize().is_ok_and(|k| k.starts_with(p))).map(|k| format!("{} holds {} whole", p.display(), k.display()))
}

/// The places where something is mounted (Linux); on a system without the list the device numbers alone tell.
fn mounts() -> Result<Vec<PathBuf>, CardError> {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(t) => Ok(t.lines().filter_map(|l| l.split(' ').nth(4)).map(|m| PathBuf::from(m.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\"))).collect()),
        Err(e) if e.kind() == ErrorKind::NotFound && !cfg!(target_os = "linux") => Ok(vec![]),
        Err(e) => refuse(500, format!("cannot read the mounted folders: {e}")),
    }
}

/// The deletion of an `rm` or a `git clean`, else None.
/// `scratch`: the folders of the config key `scratch_roots`; an `rm` strictly below one may delete fixture folders named `.git` or `.claude`.
pub fn of(form: &Form, dir: &Path, keep: &[PathBuf], own: &[PathBuf], scratch: &[PathBuf]) -> Result<Option<Deletion>, CardError> {
    let mut older = None;
    let roots = match form {
        Form::Rm { paths, deep } => rm_roots(paths, *deep, dir)?,
        Form::Aged { dir: d, age } => {
            let r: PathBuf = dir.join(d).components().collect();
            // the folder itself, never a link to one: find would not follow it either
            if !r.symlink_metadata().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", r.display())))?.is_dir() {
                return refuse(400, format!("{} is not a folder", r.display()));
            }
            older = Some((*age, crate::core::when::now() as i64));
            vec![r]
        }
        Form::Clean { letters, paths } => clean_roots(letters, paths, dir)?,
        Form::Git(_) => return Ok(None),
    };
    // a scratch root counts only as the real folder the config names: one that is a link, lies behind a link, does not exist, or holds the
    // home folder or a project root allows nothing
    let scratch: Vec<PathBuf> = scratch
        .iter()
        .filter(|s| s.canonicalize().is_ok_and(|real| real == **s)) // fallback: a scratch root that is not its own real path allows nothing
        .filter(|s| !keep.iter().any(|k| k.starts_with(s) || k.canonicalize().is_ok_and(|k| k.starts_with(s)))) // fallback: a kept folder that cannot be read is compared as written
        .cloned()
        .collect();
    let rm = matches!(form, Form::Rm { .. });
    let mounts = mounts()?;
    let mut entries = vec![];
    for r in &roots {
        // the folder is followed, the last part is not: a link is removed, never what it points to
        let (Some(up), Some(name)) = (r.parent(), r.file_name()) else { return refuse(400, format!("{} cannot be deleted from a card", r.display())) };
        let real = up.canonicalize().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", up.display())))?.join(name);
        if let Some(w) = too_big(&real, keep) {
            return refuse(400, w);
        }
        if let Some(m) = mounts.iter().find(|m| m.starts_with(&real)) {
            return refuse(400, format!("another folder or drive is mounted at {}", m.display()));
        }
        if let Some(g) = real.ancestors().skip(1).find(|a| is_repository(a)) {
            return refuse(400, format!("nothing may be deleted there: {} is a git repository", g.display()));
        }
        let fixtures = if rm && scratch.iter().any(|s| real.starts_with(s) && real != *s) { Fixtures::InScratch } else { Fixtures::Refused };
        walk(&real, own, Take { fixtures, older }, &mut entries)?;
    }
    if entries.len() > FILES_MAX {
        return refuse(400, format!("more than {FILES_MAX} files and folders: split the deletion"));
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries.dedup_by(|a, b| a.path == b.path);
    if entries.is_empty() {
        return refuse(400, if older.is_some() { "no file there is that old: the command would delete nothing" } else { "the command would delete nothing" });
    }
    // a file frees its space once, and only when every one of its names is listed
    let mut names: HashMap<(u64, u64), u64> = HashMap::new();
    for e in entries.iter().filter(|e| !e.dir) {
        *names.entry(e.ino).or_default() += 1;
    }
    for e in entries.iter_mut().filter(|e| !e.dir) {
        let n = names.get_mut(&e.ino).expect("counted above");
        if *n == e.links {
            *n = u64::MAX;
        } else {
            e.bytes = 0;
        }
    }
    // the rules, not the filer, decide that a deletion is a frozen one: from the paths that go
    let roots: std::collections::BTreeSet<PathBuf> = entries.iter().filter_map(|e| match guard(&e.path, own, Fixtures::InScratch) {
        Guard::Frozen(f) => Some(f),
        _ => None,
    }).collect();
    let frozen = roots.iter().map(|r| FrozenFolder::measure(r)).collect::<Result<Vec<_>, _>>()?;
    Ok(Some(Deletion { entries, frozen }))
}

fn rm_roots(paths: &[String], deep: bool, dir: &Path) -> Result<Vec<PathBuf>, CardError> {
    let mut roots = vec![];
    for a in paths {
        let r: PathBuf = dir.join(a).components().collect(); // drops a last / and any /./
        if a.ends_with('/') && r.is_symlink() {
            return refuse(400, format!("{a} is a link: name it without the last /, or name the folder it points to"));
        }
        let m = r.symlink_metadata().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", r.display())))?;
        if m.is_dir() && !deep {
            return refuse(400, format!("{} is a folder: rm needs -r", r.display()));
        }
        roots.push(r);
    }
    Ok(roots)
}

fn clean_roots(letters: &str, paths: &[String], dir: &Path) -> Result<Vec<PathBuf>, CardError> {
    let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?.trim_end_matches('\n'));
    let real = top.canonicalize().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", top.display())))?;
    if !dir.starts_with(&real) {
        return refuse(400, format!("git here works on another folder, {}", top.display()));
    }
    let opts: Vec<String> = letters.chars().map(|c| format!("-{c}")).collect();
    let mut list = vec!["-c", "core.quotePath=false", "clean", "-n"];
    list.extend(opts.iter().map(String::as_str));
    list.push("--");
    list.extend(paths.iter().map(String::as_str));
    let mut out = vec![];
    for l in git(dir, &list)?.lines() {
        if let Some(p) = l.strip_prefix("Would remove ") {
            if p.starts_with('"') {
                return refuse(400, format!("the name {p} holds hidden characters, so the card could not show it truly"));
            }
            if Path::new(p).components().any(|c| c == std::path::Component::ParentDir) {
                return refuse(400, format!("git names {p}, outside the card's folder"));
            }
            out.push(dir.join(p).components().collect());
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
        for p in ["/", "/tmp", "/home", "/home/u", "/usr/share/x", "/var/lib/x/status", "/mnt/c", "/mnt/c/Users", "/mnt/c/Users/Someone", "/mnt/c/Windows/win.ini", "/mnt/c/Program Files/x", "/data/projects", "/Volumes/Disk"] {
            assert!(too_big(Path::new(p), &keep).is_some(), "{p}");
        }
        for p in ["/tmp/x", "/var/tmp/x", "/home/u/Code/p/out", "/mnt/c/Users/Someone/Code/x", "/data/projects/p/out", "/opt/tool"] {
            assert_eq!(too_big(Path::new(p), &keep), None, "{p}");
        }
    }
}
