//! An owner's own file as a tile: an `apps.json` entry `{"name", "file", "offline"}` (with `group`, `note` and `icon` as other
//! tiles take them). `file` is a self-contained document on this machine, served at `/app-file/<slug>`; with `offline` true the
//! page's service worker (`web/sw.js`) keeps a copy on the phone, so it opens with this machine off.

use regex::bytes::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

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
    /// Left out: false, no copy on the phone.
    #[serde(default)]
    pub offline: bool,
}

/// Why an entry is refused. The text puts the cause first: the tile shows only its start.
#[derive(Debug)]
pub enum Refused {
    /// The file is not there: the phone may hold a copy that still opens.
    Gone(String),
    Bad(String),
}

impl Refused {
    pub fn why(&self) -> &str {
        match self {
            Refused::Gone(w) | Refused::Bad(w) => w,
        }
    }
}

impl FileApp {
    /// The entry, with its file checked as it is now; the error says what is wrong.
    pub fn parse(entry: &Map<String, Value>) -> Result<FileApp, Refused> {
        // before serde, which would name the `url` of a link entry that says `offline` and not what a file tile lacks
        if !entry.contains_key("file") {
            return Err(Refused::Bad("missing field file".to_string()));
        }
        let app: FileApp = serde_json::from_value(Value::Object(entry.clone())).map_err(|e| {
            // serde goes on to list every field it knows, which no tile has room for
            let why = e.to_string();
            Refused::Bad(why.split(", expected one of").next().expect("split yields a piece").replace('`', ""))
        })?;
        app.check()?;
        Ok(app)
    }

    /// The file's own name, for messages.
    fn name_of_file(&self) -> String {
        // fallback: a path that ends in no name (`/`, `..`) is named whole
        self.file.file_name().unwrap_or(self.file.as_os_str()).to_string_lossy().into_owned()
    }

    fn unreadable(&self, e: std::io::Error) -> Refused {
        let n = self.name_of_file();
        match e.kind() {
            std::io::ErrorKind::NotFound => Refused::Gone(format!("file not found: {n}")),
            _ => Refused::Bad(format!("cannot read {n}: {e}")),
        }
    }

    fn check(&self) -> Result<(), Refused> {
        let n = self.name_of_file();
        let bad = |why: String| Err(Refused::Bad(why));
        if !self.file.is_absolute() {
            return bad(format!("not an absolute path: {}", self.file.display()));
        }
        if !self.file.extension().and_then(|x| x.to_str()).is_some_and(|x| FILE_APP_EXTS.contains(&x.to_ascii_lowercase().as_str())) {
            return bad(format!("type not one of {}: {n}", FILE_APP_EXTS.join(", ")));
        }
        let md = std::fs::metadata(&self.file).map_err(|e| self.unreadable(e))?;
        if md.is_dir() {
            return bad(format!("is a directory: {n}"));
        }
        if !md.is_file() {
            return bad(format!("not a regular file: {n}"));
        }
        if md.len() > FILE_APP_MAX {
            return bad(too_big(&self.file));
        }
        Ok(())
    }

    /// Whether this is an HTML file holding a script or an inline handler, which the policy it is served with switches off.
    pub fn has_scripts(&self) -> Result<bool, Refused> {
        if !self.file.extension().is_some_and(|x| x.eq_ignore_ascii_case("html")) {
            return Ok(false);
        }
        Ok(holds_script(&self.read()?))
    }

    /// The bytes, capped again: the file may have changed since the check.
    pub fn read(&self) -> Result<Vec<u8>, Refused> {
        let f = std::fs::File::open(&self.file).map_err(|e| self.unreadable(e))?;
        let mut body = vec![];
        std::io::Read::read_to_end(&mut std::io::Read::take(f, FILE_APP_MAX + 1), &mut body).map_err(|e| self.unreadable(e))?;
        if body.len() as u64 > FILE_APP_MAX {
            return Err(Refused::Bad(too_big(&self.file)));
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

fn too_big(file: &Path) -> String {
    // fallback: a path that ends in no name is named whole
    format!("over {} MB: {}", FILE_APP_MAX >> 20, Path::new(file.file_name().unwrap_or(file.as_os_str())).display())
}

/// A `<script` element, or a tag with an `on...=` attribute. Comments and the text between tags do not count, nor do the
/// words inside an attribute's value.
fn holds_script(html: &[u8]) -> bool {
    static PIECE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s-u)<!--.*?(?:-->|\z)|<[a-zA-Z](?:"[^"]*"|'[^']*'|[^'">])*>"#).expect("a fixed pattern"));
    static ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?-u)[\s/]([^\s=/<>"']+)(\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?"#).expect("a fixed pattern"));
    PIECE.find_iter(html).map(|m| m.as_bytes()).filter(|t| !t.starts_with(b"<!--")).any(|tag| {
        tag.get(1..7).is_some_and(|n| n.eq_ignore_ascii_case(b"script"))
            || ATTR.captures_iter(tag).any(|a| a.get(2).is_some() && a[1].len() > 2 && a[1][..2].eq_ignore_ascii_case(b"on"))
    })
}
