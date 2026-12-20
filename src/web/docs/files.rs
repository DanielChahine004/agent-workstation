//! Files a correspondence.md refers to, and the photos in `plan/` (job.py `doc_image`, `doc_file`, `doc_file_headers`, `doc_headers`
//! and the checks of the voice connector's file read, `connector.open_checked`, which this route used). This route is reachable from
//! the user's phone: it is security code.

use super::text::{doc_type, ext_of};
use super::util::{fnmatch, is_printable, quote_all, strerror};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const DOC_MAX: usize = 200_000;
pub const DOC_IMG_MAX: usize = 20_000_000;

/// An HTML viewer runs scripts, so it must never act as the dashboard, even when its address is opened directly: the sandbox gives it
/// an origin of its own (no dashboard data, storage or API), and nothing but its own inline code and data: images may load.
pub const DOC_HTML_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'none'; form-action 'none'; base-uri 'none'; webrtc 'block'";
/// A project's `.html` file opened as a page from the file viewer (`file?page=1`): the plan pages' sandbox (scripts, no network, no
/// origin), with the fonts and media a self-contained page carries as `data:` addresses.
pub const DOC_FILE_PAGE_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; connect-src 'none'; form-action 'none'; base-uri 'none'; webrtc 'block'";

/// Why a doc could not be shown: the HTTP code and the text for the page.
#[derive(Debug, Clone, PartialEq)]
pub struct DocError {
    pub code: u16,
    pub msg: String,
}

impl DocError {
    pub fn new(code: u16, msg: impl Into<String>) -> Self {
        DocError { code, msg: msg.into() }
    }
}

const O_NOFOLLOW: i32 = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
const O_NONBLOCK: i32 = rustix::fs::OFlags::NONBLOCK.bits() as i32;
const O_DIRECTORY: i32 = rustix::fs::OFlags::DIRECTORY.bits() as i32;

/// `(bytes or None if over limit, metadata)` of a regular file that is not a symlink. Never blocks on a FIFO.
pub fn read_regular(path: &Path, limit: usize) -> std::io::Result<(Option<Vec<u8>>, std::fs::Metadata)> {
    let f = std::fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW | O_NONBLOCK).open(path)?;
    let md = f.metadata()?;
    if !md.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file"));
    }
    let mut raw = vec![];
    f.take(limit as u64 + 1).read_to_end(&mut raw)?;
    Ok((if raw.len() <= limit { Some(raw) } else { None }, md))
}

/// `(bytes, text, metadata)` of `d/correspondence.md`. 404 missing, 422 too big / not UTF-8 / has a NUL, 503 other read errors.
pub fn doc_read(d: &Path) -> Result<(Vec<u8>, String, std::fs::Metadata), DocError> {
    let (raw, md) = match read_regular(&d.join("correspondence.md"), DOC_MAX) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(DocError::new(404, "correspondence.md is missing")),
        Err(e) => return Err(DocError::new(503, format!("correspondence.md can't be read ({})", strerror(&e)))),
    };
    let Some(raw) = raw else { return Err(DocError::new(422, format!("correspondence.md is over {} bytes, too big to show here", thousands(DOC_MAX)))) };
    let text = String::from_utf8(raw.clone()).map_err(|_| DocError::new(422, "correspondence.md is not UTF-8 text"))?;
    if text.contains('\0') {
        return Err(DocError::new(422, "correspondence.md contains a NUL character"));
    }
    Ok((raw, text, md))
}

/// The photo or HTML viewer directly in `<project>/plan/`: `(MIME type, bytes)`, else None. Symlinks are refused, even inside plan/.
pub fn doc_image(d: Option<&Path>, file: Option<&str>) -> Result<Option<(&'static str, Vec<u8>)>, crate::core::Error> {
    let (Some(d), Some(file)) = (d, file) else { return Ok(None) };
    let ext = ext_of(file);
    let Some(mime) = doc_type(&ext) else { return Ok(None) };
    if !is_printable(file) || file.contains('/') || file.starts_with('.') {
        return Ok(None);
    }
    match std::fs::symlink_metadata(d.join("plan")) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::core::Error::io("stat", &d.join("plan"), e)),
    }
    let p = d.join("plan").join(file);
    match read_regular(&p, DOC_IMG_MAX) {
        Ok((Some(raw), _)) => Ok(Some((mime, raw))),
        Ok((None, _)) => Ok(None),
        // not there, a link, or not a plain file: nothing to show (Python's answer is 404 for every one of these)
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData) || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => Ok(None),
        Err(e) => Err(crate::core::Error::io("read", &p, e)),
    }
}

/// The response headers of a file from plan/. HTML is always sandboxed.
pub fn doc_headers(mime: &str) -> Vec<(String, String)> {
    let mut h = vec![("X-Content-Type-Options".to_string(), "nosniff".to_string()), ("Cache-Control".into(), "private, max-age=60".into())];
    // not a plain photo: HTML and SVG can carry script
    if !["image/png", "image/jpeg", "image/gif", "image/webp"].contains(&mime) {
        h[1].1 = "private, no-cache".into();
        h.push(("Content-Security-Policy".into(), DOC_HTML_CSP.into()));
        h.push(("Referrer-Policy".into(), "no-referrer".into()));
    }
    h
}

/// The response headers of a `doc_file` answer. No answer may run as a page of the dashboard (an SVG opened by its address could run
/// script): everything but a PDF, which a phone's viewer would then not open, is sandboxed.
pub fn doc_file_headers(mime: &str, rel: &str, download: bool) -> Vec<(String, String)> {
    let mut h = vec![
        ("Cache-Control".to_string(), "private, no-store".to_string()),
        ("Cross-Origin-Resource-Policy".into(), "same-origin".into()),
        ("Referrer-Policy".into(), "no-referrer".into()),
    ];
    if mime != "application/pdf" {
        h.push(("Content-Security-Policy".into(), "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:".into()));
    }
    if download || mime == "application/octet-stream" {
        let name = rel.trim_end_matches('/').rsplit('/').next().expect("a split has a first piece");
        h.push(("Content-Disposition".into(), format!("attachment; filename*=UTF-8''{}", quote_all(name))));
    }
    h
}

// ---------------------------------------------------------------- the checks of a file read

const REFUSED_DIRS: &[&str] = &[".git", "*.git", "state", ".ssh", ".aws", ".kube", ".docker", ".claude"];
const REFUSED_NAMES: &[&str] = &[
    ".env*", "*.env", "*.key", "*.pem", "id_*", "*credentials*", "*secret*", "*token*", "settings.local.json", ".netrc", ".npmrc", ".pypirc", ".pgpass", "hosts.yml", "*.asc", "*.p12", "*.pfx", "*.ppk",
    "*.kdbx", "*.tfstate", "*.gpg", "*.kbx", "*.jks", "*.keystore", "*.p8", "*passw*", "*apikey*", "*api_key*", "kubeconfig", "rclone.conf",
];
const ARCHIVE_EXT: &[&str] = &[
    ".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz2", ".xz", ".txz", ".zst", ".7z", ".rar", ".lz4", ".lzma", ".z", ".jar", ".whl", ".egg", ".deb", ".rpm", ".apk", ".iso", ".cab",
];

/// `f"{n:,}"`.
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A file or folder that is refused; the message says why. `Missing` is a path that leads to nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum FileErr {
    Refused(String),
    Missing(String),
}

pub(crate) fn refused(m: impl Into<String>) -> FileErr {
    FileErr::Refused(m.into())
}

/// The reason a path is always refused, else None. `parts`: its components below the folder; `mode`, `nlink`: of a regular file (a
/// file not readable by others, or with more than one link, is refused). The last component may hold "token" in its name if it is a
/// .md or .png file (notes about token use).
pub fn file_refusal(parts: &[String], mode: Option<u32>, nlink: u64) -> Option<String> {
    file_refusal_n(parts, mode, nlink, true)
}

/// [`file_refusal`] with the "token" allowance for notes switched on or off: the voice connector's file read has none (`token_notes=False`).
pub fn file_refusal_n(parts: &[String], mode: Option<u32>, nlink: u64, token_notes: bool) -> Option<String> {
    for (i, part) in parts.iter().enumerate() {
        let low = part.to_lowercase();
        let note = token_notes && i + 1 == parts.len() && (low.ends_with(".md") || low.ends_with(".png"));
        if REFUSED_DIRS.iter().any(|p| fnmatch(p, &low)) {
            return Some(format!("'{part}' is never given out (folders {}).", REFUSED_DIRS.join(", ")));
        }
        for pat in REFUSED_NAMES.iter() {
            if fnmatch(pat, &low) && !(note && *pat == "*token*") {
                return Some(format!("'{part}' is never given out (it matches {pat})."));
            }
        }
    }
    if mode.is_some_and(|m| m & 0o004 == 0) {
        return Some("files not readable by others are never given out.".into());
    }
    if nlink > 1 {
        return Some("files with more than one link are never given out.".into());
    }
    None
}

/// `text` without any absolute path (what a caller outside the PC may be told is the relative path only).
pub(crate) fn scrub(text: &str) -> String {
    rx!(r"(?:^|[^\w.~-])/(?:[\w.@+=,~-]+/)*[\w.@+=,~-]*").replace_all(text, |c: &regex::Captures| {
        let m = &c[0];
        if m.starts_with('/') { "<path>".to_string() } else { format!("{}<path>", &m[..m.chars().next().expect("a match has a first char").len_utf8()]) }
    }).into_owned()
}

pub(crate) fn oserr(e: &std::io::Error) -> String {
    scrub(&strerror(e))
}

/// `os.path.realpath(p)` (non-strict): symlinks of the part that exists are resolved; what does not exist is kept as written.
pub(crate) fn realpath(p: &Path) -> std::io::Result<PathBuf> {
    let mut resolved = PathBuf::from("/");
    let mut todo: VecDeque<OsString> = p.components().filter_map(|c| match c {
        std::path::Component::Normal(n) => Some(n.to_os_string()),
        std::path::Component::ParentDir => Some(OsString::from("..")),
        _ => None,
    }).collect();
    let mut links = 0;
    while let Some(c) = todo.pop_front() {
        if c == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&c);
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    return Err(std::io::Error::from_raw_os_error(rustix::io::Errno::LOOP.raw_os_error()));
                }
                let target = std::fs::read_link(&next)?;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for comp in target.components().rev() {
                    match comp {
                        std::path::Component::Normal(n) => todo.push_front(n.to_os_string()),
                        std::path::Component::ParentDir => todo.push_front(OsString::from("..")),
                        _ => {}
                    }
                }
            }
            Ok(_) => resolved = next,
            // what does not exist is kept as written, with the rest of the path after it
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) => resolved = next,
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
}

pub(crate) fn parts_of(p: &Path) -> Vec<String> {
    p.components().filter_map(|c| match c {
        std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    }).collect()
}

/// The real path of `rel` (relative to `root`, symlinks resolved) after every check; names the cause when it refuses.
fn resolve_under(root: &Path, rel: &str, wher: &str, token_notes: bool) -> Result<PathBuf, FileErr> {
    if rel.trim().is_empty() || rel.contains('\0') {
        return Err(refused(format!("Give a path relative to {wher}.")));
    }
    let rel = rel.trim();
    if rel.starts_with(['/', '~']) || rx!(r"^[A-Za-z]:[\\/]").is_match(rel) {
        return Err(refused(format!("Give a path relative to {wher}, not an absolute path.")));
    }
    let base = realpath(root).map_err(|_| refused("That path cannot be read."))?;
    let real = realpath(&base.join(rel)).map_err(|_| refused("That path cannot be read."))?;
    let below = real.strip_prefix(&base).map_err(|_| refused(format!("That path leads outside {wher}.")))?;
    let asked: Vec<String> = Path::new(rel).components().filter_map(|c| match c {
        std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    }).collect();
    if let Some(why) = file_refusal_n(&asked, None, 1, token_notes).or_else(|| file_refusal_n(&parts_of(below), None, 1, token_notes)) {
        return Err(refused(why));
    }
    let md = match std::fs::metadata(&real) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(FileErr::Missing(format!("No such file or folder: {rel}"))),
        Err(e) => return Err(refused(format!("That path cannot be read: {}.", oserr(&e)))),
    };
    if md.is_file() {
        if let Some(why) = file_refusal_n(&[], Some(md.mode()), md.nlink(), token_notes) {
            return Err(refused(why));
        }
    }
    Ok(real)
}

/// The real path of an open descriptor.
#[cfg(target_os = "linux")]
pub(crate) fn fd_path(f: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd()))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn fd_path(f: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes a NUL-ended path of at most PATH_MAX bytes into the buffer
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let n = buf.iter().position(|&b| b == 0).ok_or_else(|| std::io::Error::other("F_GETPATH gave no end of path"))?;
    buf.truncate(n);
    Ok(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

/// The file opened first, then checked: the real path of the open descriptor is below the folder and passes `file_refusal`, and
/// `fstat` shows a regular file with one link, readable by others. A path swapped for a link after `resolve_under` is caught here.
pub(crate) fn open_checked(root: &Path, rel: &str, wher: &str, token_notes: bool, directory: bool) -> Result<(std::fs::File, std::fs::Metadata, PathBuf), FileErr> {
    let real = resolve_under(root, rel, wher, token_notes)?;
    let flags = O_NOFOLLOW | O_NONBLOCK | if directory { O_DIRECTORY } else { 0 };
    let f = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(&real).map_err(|e| {
        if directory && e.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) {
            refused(format!("{rel} is a file; use get_file."))
        } else {
            refused(format!("That path cannot be opened: {}.", oserr(&e)))
        }
    })?;
    let base = realpath(root).map_err(|e| refused(format!("That path cannot be checked: {}.", oserr(&e))))?;
    let now_real = fd_path(&f).map_err(|e| refused(format!("That path cannot be checked: {}.", oserr(&e))))?;
    let below = now_real.strip_prefix(&base).map_err(|_| refused(format!("That path leads outside {wher}.")))?;
    let md = f.metadata().map_err(|e| refused(format!("That path cannot be checked: {}.", oserr(&e))))?;
    let mut why = file_refusal_n(&parts_of(below), None, 1, token_notes);
    if why.is_none() && !directory {
        why = if md.is_dir() {
            Some(format!("{rel} is a folder{}", if wher == "the Code folder" { "; use list_files." } else { ", not a file." }))
        } else if !md.is_file() {
            Some(format!("{rel} is not a regular file."))
        } else {
            file_refusal_n(&[], Some(md.mode()), md.nlink(), token_notes)
        };
    }
    match why {
        Some(w) => Err(refused(w)),
        None => Ok((f, md, now_real)),
    }
}

/// The bytes hold a private key or a cloud secret. NUL bytes are dropped for a second look, which reads UTF-16.
pub fn holds_key(raw: &[u8]) -> bool {
    let re = rx_bytes!(r"(?-u)PRIVATE KEY(?: BLOCK)?-----|PuTTY-User-Key-File|(?i:aws_secret_access_key)");
    re.is_match(raw) || (raw.contains(&0) && re.is_match(&raw.iter().copied().filter(|b| *b != 0).collect::<Vec<u8>>()))
}

fn archive_magic(raw: &[u8]) -> bool {
    rx_bytes!(r"(?s-u)^(?:PK(?:\x03\x04|\x05\x06|\x07\x08)|\x1f\x8b|BZh[1-9]1AY&SY|\xfd7zXZ\x00|\x28\xb5\x2f\xfd|7z\xbc\xaf\x27\x1c|Rar!\x1a\x07|!<arch>\n|\x04\x22\x4d\x18|\xed\xab\xee\xdb|.{257}ustar)").is_match(raw)
}

/// The file `rel` (relative to the project folder `d`) that its correspondence.md refers to; read only. The error says why, without
/// absolute paths. The checks are those of the voice connector's file read with the project folder as the root, except that a .md or
/// .png name may hold "token"; and further: no archive, no "..", nothing named with a leading dot or under such a folder, and only
/// names the folder lists.
pub fn doc_file(d: Option<&Path>, rel: Option<&str>) -> Result<(String, Vec<u8>), DocError> {
    let wher = "this project's folder";
    let Some(d) = d.filter(|d| d.join("correspondence.md").is_file()) else { return Err(DocError::new(404, "There is no such project.")) };
    let Some(rel) = rel.filter(|r| !r.trim().is_empty() && is_printable(r)) else { return Err(DocError::new(403, format!("Give a path relative to {wher}."))) };
    let rel = rel.trim();
    let asked: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if asked.contains(&"..") {
        return Err(DocError::new(403, "A path with \"..\" is not served."));
    }
    let hidden = "is never served (its name, or its folder's, starts with a dot).";
    if !rel.starts_with(['/', '~']) {
        if let Some(part) = asked.iter().find(|p| p.starts_with('.')) {
            return Err(DocError::new(403, format!("'{part}' {hidden}")));
        }
    }
    let (mut f, md, real) = open_checked(d, rel, wher, true, false).map_err(|e| match e {
        FileErr::Missing(m) => DocError::new(404, m),
        FileErr::Refused(m) => DocError::new(403, m),
    })?;
    let at = realpath(d).map_err(|e| DocError::new(403, format!("That path cannot be read: {}.", oserr(&e))))?;
    let mut at_dir = at.clone();
    for part in parts_of(real.strip_prefix(&at).map_err(|_| DocError::new(403, format!("That path leads outside {wher}.")))?) {
        if part.starts_with('.') {
            return Err(DocError::new(403, format!("'{part}' {hidden}")));
        }
        // NTFS under /mnt/c also answers to names it does not list (8.3 short names, other letter case): those would pass every check on names above
        let listed = std::fs::read_dir(&at_dir).map_err(|e| DocError::new(403, format!("That path cannot be read: {}.", oserr(&e))))?;
        let mut found = false;
        for e in listed {
            let e = e.map_err(|e| DocError::new(403, format!("That path cannot be read: {}.", oserr(&e))))?;
            if e.file_name().to_string_lossy() == part {
                found = true;
                break;
            }
        }
        if !found {
            return Err(DocError::new(404, format!("No file is listed under that name: {rel}")));
        }
        at_dir = at_dir.join(&part);
    }
    if md.len() as usize > DOC_IMG_MAX {
        return Err(DocError::new(413, format!("The file is {} bytes; the dashboard sends at most {DOC_IMG_MAX} bytes.", md.len())));
    }
    let mut raw = vec![];
    (&mut f).take(DOC_IMG_MAX as u64 + 1).read_to_end(&mut raw).map_err(|e| DocError::new(403, format!("That path cannot be read: {}.", oserr(&e))))?;
    if holds_key(&raw) {
        return Err(DocError::new(403, "This file holds a private key or a secret key and is never served."));
    }
    let ext = ext_of(rel);
    if ARCHIVE_EXT.contains(&ext.as_str()) || archive_magic(&raw) {
        return Err(DocError::new(403, "This is an archive (a zip container too: docx, xlsx, npz): its contents cannot be checked, so it is not served."));
    }
    if let Some(m) = doc_type(&ext).filter(|m| m.starts_with("image/")) {
        return Ok((m.to_string(), raw));
    }
    if ext == ".pdf" && raw.starts_with(b"%PDF") {
        return Ok(("application/pdf".into(), raw));
    }
    // fallback: a file that is not UTF-8 text is served as an octet stream, as Python does
    if std::str::from_utf8(&raw).is_err() {
        return Ok(("application/octet-stream".into(), raw));
    }
    Ok((if raw.contains(&0) { "application/octet-stream" } else { "text/plain; charset=utf-8" }.into(), raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn project(name: &str) -> PathBuf {
        let d = scratch(name);
        std::fs::write(d.join("correspondence.md"), "# P\n").unwrap();
        std::fs::create_dir_all(d.join("data")).unwrap();
        std::fs::create_dir_all(d.join(".hidden")).unwrap();
        std::fs::create_dir_all(d.join("plan")).unwrap();
        std::fs::write(d.join("notes.txt"), "notes\n").unwrap();
        std::fs::write(d.join("data/table.csv"), "x,y\n1,2\n").unwrap();
        std::fs::write(d.join(".hidden/a.txt"), "x").unwrap();
        std::fs::write(d.join("my_token_notes.md"), "tokens used\n").unwrap();
        std::fs::write(d.join("my_token.txt"), "t").unwrap();
        std::fs::write(d.join("secrets.txt"), "s").unwrap();
        // the marker is put together here so that this file holds no key block
        std::fs::write(d.join("key.txt"), format!("-----BEGIN RSA {} KEY-----\nabc\n", "PRIVATE")).unwrap();
        std::fs::write(d.join("bundle.dat"), b"PK\x03\x04rest").unwrap();
        std::fs::write(d.join("bundle.tar"), "x").unwrap();
        std::fs::write(d.join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(d.join("doc.pdf"), b"%PDF-1.4 x").unwrap();
        std::fs::write(d.join("pic.png"), b"\x89PNG").unwrap();
        std::fs::write(d.join("plan/viewer.html"), "<p>x</p>").unwrap();
        std::fs::write(d.join("plan/a.png"), b"\x89PNG").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", d.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(d.join("notes.txt"), d.join("plan/inlink.png")).unwrap();
        std::os::unix::fs::symlink("..", d.join("data/up")).unwrap();
        std::fs::write(d.join("noread.txt"), "x").unwrap();
        std::fs::set_permissions(d.join("noread.txt"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        d
    }

    fn get(d: &Path, rel: &str) -> Result<(String, usize), (u16, String)> {
        doc_file(Some(d), Some(rel)).map(|(m, b)| (m, b.len())).map_err(|e| (e.code, e.msg))
    }

    #[test]
    fn the_listed_file_is_served_with_its_type() {
        let d = project("files-ok");
        assert_eq!(get(&d, "notes.txt"), Ok(("text/plain; charset=utf-8".into(), 6)));
        assert_eq!(get(&d, "  data/table.csv "), Ok(("text/plain; charset=utf-8".into(), 8)));
        assert_eq!(get(&d, "pic.png").unwrap().0, "image/png");
        assert_eq!(get(&d, "doc.pdf").unwrap().0, "application/pdf");
        assert_eq!(get(&d, "blob.bin").unwrap().0, "application/octet-stream");
        // a .md or .png name may hold "token"
        assert_eq!(get(&d, "my_token_notes.md").unwrap().0, "text/plain; charset=utf-8");
    }

    #[test]
    fn every_refusal_says_why_and_leaks_no_path() {
        let d = project("files-refuse");
        std::os::unix::fs::symlink(d.join("secrets.txt"), d.join("fine.txt")).unwrap();
        let rel_abs = "Give a path relative to this project's folder, not an absolute path.";
        let dotted = "'.hidden' is never served (its name, or its folder's, starts with a dot).";
        let arch = "This is an archive (a zip container too: docx, xlsx, npz): its contents cannot be checked, so it is not served.";
        // expected: job.py doc_file (commit 366f830) on the same tree, one answer per path
        let cases: [(&str, u16, &str); 17] = [
            ("../beta/correspondence.md", 403, "A path with \"..\" is not served."),
            ("data/../notes.txt", 403, "A path with \"..\" is not served."),
            (".hidden/a.txt", 403, dotted),
            ("/etc/passwd", 403, rel_abs),
            ("~/x", 403, rel_abs),
            ("my_token.txt", 403, "'my_token.txt' is never given out (it matches *token*)."),
            ("secrets.txt", 403, "'secrets.txt' is never given out (it matches *secret*)."),
            ("noread.txt", 403, "files not readable by others are never given out."),
            ("key.txt", 403, "This file holds a private key or a secret key and is never served."),
            ("bundle.dat", 403, arch),
            ("bundle.tar", 403, arch),
            ("nope.txt", 404, "No such file or folder: nope.txt"),
            ("link.txt", 403, "That path leads outside this project's folder."),
            ("data", 403, "data is a folder, not a file."),
            ("   ", 403, "Give a path relative to this project's folder."),
            ("fine.txt", 403, "'secrets.txt' is never given out (it matches *secret*)."),
            ("a\u{0}b", 403, "Give a path relative to this project's folder."),
        ];
        for (rel, code, msg) in cases {
            assert_eq!(get(&d, rel), Err((code, msg.to_string())), "{rel:?}");
            assert!(!msg.contains(d.to_str().unwrap()));
        }
        // a link that stays inside the folder is followed, as Python does
        assert_eq!(get(&d, "data/up/notes.txt"), Ok(("text/plain; charset=utf-8".into(), 6)));
        assert_eq!(doc_file(None, Some("notes.txt")).unwrap_err(), DocError::new(404, "There is no such project."));
    }

    #[test]
    fn a_link_inside_the_folder_to_a_refused_name_is_refused() {
        let d = project("files-inlink");
        std::os::unix::fs::symlink(d.join("secrets.txt"), d.join("fine.txt")).unwrap();
        let e = get(&d, "fine.txt").unwrap_err();
        assert_eq!(e.0, 403);
        assert!(e.1.contains("secret"), "{}", e.1);
    }

    #[test]
    fn the_plan_photo_refuses_links_and_odd_names() {
        let d = project("files-photo");
        assert_eq!(doc_image(Some(&d), Some("a.png")).unwrap().unwrap().0, "image/png");
        assert_eq!(doc_image(Some(&d), Some("viewer.html")).unwrap().unwrap().0, "text/html; charset=utf-8");
        for bad in ["inlink.png", "nope.png", "a.txt", ".a.png", "x/a.png", "a.png/"] {
            assert!(doc_image(Some(&d), Some(bad)).unwrap().is_none(), "{bad}");
        }
        assert!(doc_image(None, Some("a.png")).unwrap().is_none());
        assert!(doc_image(Some(&d), None).unwrap().is_none());
    }

    #[test]
    fn headers_as_python() {
        let h = |v: Vec<(String, String)>, k: &str| v.iter().find(|(n, _)| n == k).map(|x| x.1.clone());
        assert_eq!(h(doc_headers("image/png"), "Cache-Control").as_deref(), Some("private, max-age=60"));
        assert!(h(doc_headers("image/png"), "Content-Security-Policy").is_none());
        assert_eq!(h(doc_headers("text/html; charset=utf-8"), "Cache-Control").as_deref(), Some("private, no-cache"));
        assert_eq!(h(doc_headers("image/svg+xml"), "Content-Security-Policy").as_deref(), Some(DOC_HTML_CSP));
        assert!(h(doc_file_headers("application/pdf", "a.pdf", false), "Content-Security-Policy").is_none());
        assert_eq!(h(doc_file_headers("text/plain", "d/ü x.csv", true), "Content-Disposition").as_deref(), Some("attachment; filename*=UTF-8''%C3%BC%20x.csv"));
        assert!(h(doc_file_headers("application/octet-stream", "a.bin", false), "Content-Disposition").is_some());
    }

    #[test]
    fn reading_the_plan_has_the_documented_errors() {
        let d = scratch("files-read");
        assert_eq!(doc_read(&d).unwrap_err(), DocError::new(404, "correspondence.md is missing"));
        std::fs::write(d.join("correspondence.md"), vec![b'a'; DOC_MAX + 1]).unwrap();
        assert_eq!(doc_read(&d).unwrap_err(), DocError::new(422, "correspondence.md is over 200,000 bytes, too big to show here"));
        std::fs::write(d.join("correspondence.md"), [0xffu8]).unwrap();
        assert_eq!(doc_read(&d).unwrap_err(), DocError::new(422, "correspondence.md is not UTF-8 text"));
        std::fs::write(d.join("correspondence.md"), "a\0b").unwrap();
        assert_eq!(doc_read(&d).unwrap_err(), DocError::new(422, "correspondence.md contains a NUL character"));
        std::fs::remove_file(d.join("correspondence.md")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", d.join("correspondence.md")).unwrap();
        assert_eq!(doc_read(&d).unwrap_err().code, 503, "a link is not read");
    }
}
