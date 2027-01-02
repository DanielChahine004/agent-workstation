//! An owner's own file as a tile: an `apps.json` entry `{"name", "file", "offline"}` (with `group`, `note` and `icon` as other
//! tiles take them). `file` is a self-contained document on this machine, served at `/app-file/<slug>`; with `offline` true the
//! page's service worker (`web/sw.js`) keeps a copy on the phone, so it opens with this machine off.

use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// The largest file served: a phone keeps the whole of it.
pub const FILE_APP_MAX: u64 = 20 << 20;
/// The file name extensions served.
const FILE_APP_EXTS: [&str; 6] = ["html", "pdf", "png", "jpg", "svg", "txt"];
/// What a self-contained document needs: its own styles, and pictures and fonts written into it. No script, no request.
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileApp {
    pub name: String,
    pub group: Option<String>,
    pub note: Option<String>,
    pub icon: Option<String>,
    pub file: PathBuf,
    pub offline: bool,
}

impl FileApp {
    /// The entry, with its file checked as it is now; the error says what is wrong.
    pub fn parse(entry: &Map<String, Value>) -> Result<FileApp, String> {
        let app: FileApp = serde_json::from_value(Value::Object(entry.clone())).map_err(|e| format!("this apps.json entry is not a file tile: {e}"))?;
        app.check()?;
        Ok(app)
    }

    fn check(&self) -> Result<(), String> {
        let shown = self.file.display();
        if !self.file.is_absolute() {
            return Err(format!("file `{shown}` is not an absolute path"));
        }
        if !self.file.extension().and_then(|x| x.to_str()).is_some_and(|x| FILE_APP_EXTS.contains(&x.to_ascii_lowercase().as_str())) {
            return Err(format!("file `{shown}` is not one of {}", FILE_APP_EXTS.join(", ")));
        }
        let md = std::fs::metadata(&self.file).map_err(|e| format!("cannot read {shown}: {e}"))?;
        if md.is_dir() {
            return Err(format!("file `{shown}` is a directory"));
        }
        if !md.is_file() {
            return Err(format!("file `{shown}` is not a regular file"));
        }
        if md.len() > FILE_APP_MAX {
            return Err(too_big(&self.file));
        }
        Ok(())
    }

    /// The bytes, capped again: the file may have changed since the check.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        let shown = self.file.display();
        let f = std::fs::File::open(&self.file).map_err(|e| format!("cannot read {shown}: {e}"))?;
        let mut body = vec![];
        std::io::Read::read_to_end(&mut std::io::Read::take(f, FILE_APP_MAX + 1), &mut body).map_err(|e| format!("cannot read {shown}: {e}"))?;
        if body.len() as u64 > FILE_APP_MAX {
            return Err(too_big(&self.file));
        }
        Ok(body)
    }

    /// `Content-Security-Policy` of the answer: sandboxed like every app answer, except a PDF, which Chrome does not show
    /// from a sandboxed answer (its viewer runs no script of the document in this page's origin).
    pub fn policy(&self) -> String {
        if self.file.extension().is_some_and(|x| x.eq_ignore_ascii_case("pdf")) {
            CSP.to_string()
        } else {
            format!("sandbox allow-popups; {CSP}")
        }
    }
}

fn too_big(file: &std::path::Path) -> String {
    format!("file `{}` is over {} MB", file.display(), FILE_APP_MAX >> 20)
}
