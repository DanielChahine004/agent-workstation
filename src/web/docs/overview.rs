//! A project's own overview page, `plan/overview.html`: whether it is there (the page shows its button from that) and the one route
//! that serves it, `GET /api/plan-doc/<p>/overview`. The file is other sessions' output: this is security code.

use super::files::{holds_key, open_checked, oserr, realpath, DocError, FileErr};
use crate::web::http::Out;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The only file served this way, below a project's folder.
const FILE: &str = "plan/overview.html";

/// The most the dashboard shows.
pub const MAX: usize = 5_000_000;

/// `sandbox` (no allowance): the page gets an origin of its own, so it cannot reach the dashboard, and runs no script, form, popup,
/// refresh or top-level navigation, also when its address is opened directly. `default-src 'none'`: nothing is loaded from anywhere.
/// `img-src data:` and `style-src 'unsafe-inline'`: the pictures and styles a self-contained page carries inside itself.
/// `web/http.rs` adds `frame-ancestors 'self'`: only the dashboard may frame it.
const CSP: &str = "sandbox; default-src 'none'; img-src data:; style-src 'unsafe-inline'";

/// The `overview` field of a project's data: None without the file; its modified time `t`; or `t` null and the cause when the file
/// cannot be looked at (the button is still shown, and opening it names the cause).
pub fn listing(d: &Path) -> Option<Value> {
    match std::fs::symlink_metadata(d.join(FILE)) {
        Ok(m) => Some(json!({"t": m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9})),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => None, // fallback: a project with no such file has no overview: no button
        Err(e) => Some(json!({"t": null, "error": oserr(&e)})),
    }
}

/// The bytes of the project's overview page. A link (the file or `plan/`), anything but a plain file, a path that leads elsewhere and
/// an oversize file are refused; then the checks of every project file read (`files::open_checked`) and the key check.
fn read(d: &Path) -> Result<Vec<u8>, DocError> {
    let missing = || DocError::new(404, format!("This project has no {FILE}."));
    for (rel, only) in [("plan", "a plain folder is served from"), (FILE, "a plain file is served")] {
        match std::fs::symlink_metadata(d.join(rel)) {
            Ok(m) if m.file_type().is_symlink() => return Err(DocError::new(403, format!("{rel} is a link; only {only}."))),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Err(missing()), // fallback: none: an absent file is refused with a 404 that names it
            Err(e) => return Err(DocError::new(403, format!("{rel} cannot be read: {}.", oserr(&e)))),
        }
    }
    let (f, md, real) = open_checked(d, FILE, "this project's folder", false, false).map_err(|e| match e {
        FileErr::Missing(m) => DocError::new(404, m),
        FileErr::Refused(m) => DocError::new(403, m),
    })?;
    // the open file is the fixed path itself: a link put there since the check above would lead somewhere else
    let base = realpath(d).map_err(|e| DocError::new(403, format!("{FILE} cannot be checked: {}.", oserr(&e))))?;
    if real != base.join(FILE) {
        return Err(DocError::new(403, format!("{FILE} is a link; only a plain file is served.")));
    }
    let over = |n: u64| DocError::new(413, format!("{FILE} is {n} bytes; the dashboard shows at most {MAX} bytes."));
    if md.len() > MAX as u64 {
        return Err(over(md.len()));
    }
    let mut raw = vec![];
    f.take(MAX as u64 + 1).read_to_end(&mut raw).map_err(|e| DocError::new(403, format!("{FILE} cannot be read: {}.", oserr(&e))))?;
    if raw.len() > MAX {
        return Err(over(raw.len() as u64)); // it grew while it was read
    }
    if holds_key(&raw) {
        return Err(DocError::new(403, "This file holds a private key or a secret key and is never served."));
    }
    Ok(raw)
}

/// The answer for the folder of a known project.
pub fn serve(d: &Path) -> Out {
    match read(d) {
        Err(e) => Out::new(e.code, e.msg, "text/plain; charset=utf-8"),
        Ok(raw) => Out::new(200, raw, "text/html; charset=utf-8")
            .header("Content-Security-Policy", CSP)
            .header("X-Content-Type-Options", "nosniff")
            .header("Cache-Control", "private, no-store")
            .header("Cross-Origin-Resource-Policy", "same-origin")
            .header("Referrer-Policy", "no-referrer"),
    }
}
