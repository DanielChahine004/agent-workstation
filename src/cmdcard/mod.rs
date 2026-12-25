//! Command cards: a command an agent may not run itself, run by the user's tap. The agent files it (`job command propose`), the card on the
//! Map shows the exact command and what it deletes, and only the dashboard page's own request runs it (as the Go card starts a session): no
//! command line, idle start, Voice or loop stand-in can. Every rule is checked when the card is filed and again at the tap.
//!
//! A card may wait for a condition ([`When`]): a tap while it does not hold arms the card, and the dashboard runs it once it holds; nothing
//! runs untapped. A paste-only card ([`Place`]) holds a text the dashboard cannot or must not run (sudo, the Windows side, stopping WSL): it
//! is never run here; the user copies it and says "I ran it".

pub mod cli;
pub mod desk;
pub mod effect;
pub mod rules;
pub mod run;

use crate::core::record::JobRecord;
use crate::core::state::{write_atomic, FileLock, Mode, State};
use crate::gocard::sha256;
use crate::web::pagetoken::PageTokens;
use effect::Deletion;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const TITLE_MAX: usize = 80;
pub const NOTE_MAX: usize = 300;
/// An ended card is kept this long.
const KEEP_S: f64 = 24.0 * 3600.0;
/// The most of a command's output a card holds.
pub const OUT_MAX: usize = 4000;
/// A tap on a card that waits for its condition counts this long; after it the card needs a new tap.
pub const ARM_S: f64 = 24.0 * 3600.0;
/// The most lines a paste-only card holds.
pub const PASTE_LINES_MAX: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct CardError {
    pub code: u16,
    pub msg: String,
}

impl CardError {
    pub fn new(code: u16, msg: impl Into<String>) -> CardError {
        CardError { code, msg: msg.into() }
    }
}

impl std::fmt::Display for CardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub fn refuse<T>(code: u16, msg: impl Into<String>) -> Result<T, CardError> {
    Err(CardError::new(code, msg))
}

/// What an agent files.
pub struct Ask<'a> {
    pub title: &'a str,
    pub why: &'a str,
    /// How to get back what the command removes or changes.
    pub back: &'a str,
    pub by: &'a str,
    /// The Claude session that asks; it hears the result.
    pub session: Option<&'a str>,
    pub dir: &'a Path,
    pub cmd: &'a [String],
}

/// What a card waits for before it may run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum When {
    /// Nothing: it runs at the tap.
    #[default]
    Now,
    /// No job is running or waiting to run.
    NoJobs,
    /// No job of this project is.
    NoJobsOf(String),
}

impl When {
    /// `no-jobs`, or `no-jobs-of PROJECT` (also written `no-jobs-of=PROJECT`).
    pub fn parse(t: &str) -> Result<When, CardError> {
        let t = t.trim();
        if t.is_empty() {
            return Ok(When::Now);
        }
        if t == "no-jobs" {
            return Ok(When::NoJobs);
        }
        let name = t.strip_prefix("no-jobs-of").and_then(|r| r.strip_prefix([' ', '=', ':'])).map(str::trim);
        match name {
            Some(n) if !n.is_empty() && n.chars().count() <= 64 && n.chars().all(|c| c.is_alphanumeric() || "._-".contains(c)) => Ok(When::NoJobsOf(n.to_string())),
            _ => refuse(400, "--when takes no-jobs, or 'no-jobs-of PROJECT' with the project's plain name"),
        }
    }

    /// As the card stores and shows it; empty for [`When::Now`].
    pub fn text(&self) -> String {
        match self {
            When::Now => String::new(),
            When::NoJobs => "no-jobs".into(),
            When::NoJobsOf(p) => format!("no-jobs-of {p}"),
        }
    }

    /// The jobs that keep the card waiting: those running or about to, of every project or of the one named.
    pub fn blocking<'a>(&self, live: &'a [JobRecord]) -> Vec<&'a JobRecord> {
        live.iter().filter(|j| j.is_live()).filter(|j| match self {
            When::Now => false,
            When::NoJobs => true,
            When::NoJobsOf(p) => j.str("project") == Some(p.as_str()),
        }).collect()
    }
}

/// Where the user pastes a paste-only card's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A Windows terminal opened as administrator.
    WindowsAdmin,
    /// A WSL or Linux terminal; the text asks for the user's password.
    WslSudo,
}

impl Place {
    pub fn parse(t: &str) -> Result<Place, CardError> {
        match t {
            "windows-admin" => Ok(Place::WindowsAdmin),
            "wsl-sudo" => Ok(Place::WslSudo),
            _ => refuse(400, "--where takes windows-admin or wsl-sudo"),
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Place::WindowsAdmin => "windows-admin",
            Place::WslSudo => "wsl-sudo",
        }
    }
}

/// What a card may carry beside [`Ask`].
#[derive(Debug, Clone, Default)]
pub struct More<'a> {
    /// What can go wrong, in the user's words; required on a paste-only card.
    pub risk: &'a str,
    pub when: When,
    /// A paste-only card: `Ask::cmd` then holds the text, one line each, and `Ask::dir` and `Ask::back` are not used.
    pub paste: Option<Place>,
}

#[derive(Clone)]
pub struct Store {
    pub state: State,
    /// Folders no card deletes whole: the home folder and the project roots.
    pub keep: Vec<PathBuf>,
    pub never: Vec<String>,
    /// This tool's state folder and config file, each also as its links resolve.
    pub own: Vec<PathBuf>,
    /// The config key `scratch_roots`.
    pub scratch: Vec<PathBuf>,
}

/// The taps on waiting cards: `(state folder, card id)` to `(time of the tap, what it saw)`.
type Taps = std::collections::HashMap<(PathBuf, String), (f64, String)>;

/// What a command may do, worked out fresh from the disk.
struct Checked {
    /// What git is asked; None for a deletion of files.
    git: Option<rules::GitRun>,
    deletion: Option<Deletion>,
}

impl Checked {
    fn to(&self) -> &str {
        self.git.as_ref().map_or("", |g| &g.to) // fallback: only a push has an address
    }

    fn does(&self) -> &[String] {
        self.git.as_ref().map_or(&[], |g| &g.does) // fallback: a deletion of files shows its list instead
    }
}

fn text<'a>(r: &'a Value, k: &str) -> Result<&'a str, CardError> {
    r.get(k).and_then(Value::as_str).ok_or_else(|| CardError::new(500, format!("the stored card has no text in {k}")))
}

fn argv(r: &Value) -> Result<Vec<String>, CardError> {
    r.get("cmd").and_then(Value::as_array).and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect()).ok_or_else(|| CardError::new(500, "the stored card has no command"))
}

/// sha256 of what the card shows; the page sends the hash of what it drew, so the server runs only what the user saw.
pub fn shown_hash(r: &Value) -> Result<String, CardError> {
    let effect = r["effect"]["hash"].as_str().unwrap_or(""); // fallback: a command that is no deletion has no list
    let does = r["does"].as_array().and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>()).ok_or_else(|| CardError::new(500, "the stored card does not say what it does"))?.join("\n");
    // fallback: a card filed before these fields existed has none of them, and neither has the page's copy of it
    let more = |k: &str| r[k].as_str().unwrap_or("");
    let parts = [text(r, "title")?, text(r, "why")?, text(r, "back")?, text(r, "by")?, text(r, "dir")?, text(r, "text")?, text(r, "to")?, &does, effect, more("risk"), more("when"), more("kind"), more("place")];
    Ok(sha256::hex(parts.join("\0").as_bytes()))
}

impl Store {
    pub fn of(ctx: &crate::cli::ctx::Ctx) -> Store {
        let mut own = vec![ctx.state.dir().to_path_buf()];
        own.extend(crate::core::config::config_path(&crate::core::config::real_env)); // fallback: with no config path there is no config file to protect
        let real: Vec<PathBuf> = own.iter().filter_map(|p| p.canonicalize().ok()).collect(); // fallback: a file that does not exist has no other spelling
        own.extend(real);
        Store { own, state: ctx.state.clone(), keep: std::iter::once(&ctx.home).chain(&ctx.cfg.project_roots).cloned().collect(), never: ctx.cfg.command_never.clone(), scratch: ctx.cfg.scratch_roots.clone() }
    }

    fn file(&self) -> PathBuf {
        self.state.dir().join("command_cards.json")
    }

    fn lock(&self) -> Result<FileLock, CardError> {
        FileLock::acquire(&self.state.dir().join("command_cards.lock")).map_err(|e| CardError::new(500, e.to_string()))
    }

    fn load(&self) -> Result<Vec<Value>, CardError> {
        let p = self.file();
        let t = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return refuse(500, format!("cannot read {}: {e}", p.display())),
        };
        serde_json::from_str(&t).map_err(|e| CardError::new(500, format!("{} is not a list of cards: {e}", p.display())))
    }

    fn save(&self, recs: &[Value]) -> Result<(), CardError> {
        let t = serde_json::to_string_pretty(recs).expect("JSON serialises");
        write_atomic(&self.file(), t.as_bytes(), Mode::Secret).map_err(|e| CardError::new(500, e.to_string()))
    }

    fn check(&self, cmd: &[String], dir: &Path) -> Result<Checked, CardError> {
        // the folder the card shows must still be that folder, not a link put in its place
        if !dir.canonicalize().is_ok_and(|d| d == dir) || !dir.is_dir() {
            return refuse(400, format!("{} is no longer the folder it was", dir.display()));
        }
        let form = rules::check(cmd, dir, &self.never, &self.own)?;
        let deletion = effect::of(&form, dir, &self.keep, &self.own, &self.scratch)?;
        Ok(Checked { git: if let rules::Form::Git(g) = form { Some(g) } else { None }, deletion })
    }

    /// Store one ready card. It runs nothing.
    pub fn propose(&self, a: &Ask, now: f64) -> Result<Value, CardError> {
        self.propose_with(a, &More::default(), now)
    }

    /// [`Store::propose`] with a risk line, a condition, or as a paste-only card.
    pub fn propose_with(&self, a: &Ask, m: &More, now: f64) -> Result<Value, CardError> {
        let paste = m.paste.is_some();
        // (option, text, most characters, may be left out)
        for (name, t, max, free) in [("--title", a.title, TITLE_MAX, false), ("--why", a.why, NOTE_MAX, false), ("--back", a.back, NOTE_MAX, paste), ("--by", a.by, NOTE_MAX, false), ("--risk", m.risk, NOTE_MAX, !paste)] {
            let n = t.trim().chars().count();
            if (n == 0 && !free) || n > max || rules::hidden_text(t) {
                return refuse(400, format!("{name} must be 1 to {max} characters with no line break or hidden character"));
            }
        }
        let mut b = [0u8; 4];
        crate::core::random::fill(&mut b).map_err(|e| CardError::new(500, format!("no random bytes: {e}")))?;
        let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let mut rec = if let Some(place) = m.paste {
            let lines = paste_lines(a.cmd)?;
            json!({"dir": "", "cmd": lines, "text": lines.join("\n"), "to": "", "does": [], "effect": null, "kind": "paste", "place": place.text()})
        } else {
            let dir = a.dir.canonicalize().map_err(|e| CardError::new(400, format!("cannot use the folder {}: {e}", a.dir.display())))?;
            if !dir.is_dir() || dir.to_str().is_none_or(rules::hidden_text) {
                return refuse(400, format!("{} is not a folder a card can show", dir.display()));
            }
            let c = self.check(a.cmd, &dir)?;
            json!({"dir": dir.display().to_string(), "cmd": a.cmd, "text": crate::cli::text::shlex_join(a.cmd), "to": c.to(), "does": c.does(), "effect": c.deletion.as_ref().map(Deletion::summary)})
        };
        for (k, v) in [("id", json!(id)), ("title", json!(a.title.trim())), ("why", json!(a.why.trim())), ("back", json!(a.back.trim())), ("by", json!(a.by.trim())), ("session", json!(a.session)),
                       ("risk", json!(m.risk.trim())), ("when", json!(m.when.text())), ("created", json!(now)), ("status", json!("ready"))] {
            rec[k] = v;
        }
        let _l = self.lock()?;
        let mut recs = self.load()?;
        if recs.iter().any(|r| r["status"] == "ready" && r["text"] == rec["text"] && r["dir"] == rec["dir"]) {
            return refuse(409, "a card for this command in this folder already waits for the user");
        }
        recs.push(rec.clone());
        self.save(&recs)?;
        Ok(rec)
    }

    /// The cards, oldest first: one left `running` past every limit is failed, and an ended one goes after a day.
    pub fn records(&self, now: f64) -> Result<Vec<Value>, CardError> {
        let _l = if crate::core::state::is_shadow() { None } else { Some(self.lock()?) };
        let mut recs = self.load()?;
        let before = recs.clone();
        for r in recs.iter_mut() {
            if _l.is_some() && r["status"] == "running" && self.stopped(r)? {
                r["status"] = json!("failed");
                r["done_t"] = json!(now);
                r["result"] = json!("The dashboard stopped while it ran, so part of it may be done.");
            }
        }
        let old = |r: &Value| r["done_t"].as_f64().is_some_and(|t| now - t > KEEP_S);
        // a card's lock file goes with its record, never before: a file replaced under a run would read as a free lock
        for r in recs.iter().filter(|r| _l.is_some() && old(r)) {
            for p in [self.run_lock(text(r, "id")?), self.log(text(r, "id")?), run::kept(&self.log(text(r, "id")?))] {
                match std::fs::remove_file(p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return refuse(500, format!("cannot remove a card's lock or output file: {e}")),
                    _ => {} // fallback: a card that was never tapped has neither file
                }
            }
        }
        // a tap on a waiting card is good for a day
        let mut taps = self.taps();
        for r in recs.iter_mut().filter(|_| _l.is_some()) {
            let key = (self.state.dir().to_path_buf(), text(r, "id")?.to_string());
            if taps.get(&key).is_some_and(|(t, _)| now - t > ARM_S) {
                taps.remove(&key);
                r["note"] = json!("Your tap waited a day for the condition and no longer counts: tap again.");
            }
        }
        recs.retain(|r| !old(r));
        if _l.is_some() && recs != before {
            self.save(&recs)?;
        }
        // what the file says of a tap counts for nothing: a tap is shown only from this server's memory
        for r in recs.iter_mut() {
            let key = (self.state.dir().to_path_buf(), text(r, "id")?.to_string());
            let o = r.as_object_mut().ok_or_else(|| CardError::new(500, "a stored card is not an object"))?;
            match taps.get(&key).filter(|_| o.get("status").is_some_and(|s| s == "ready")) {
                Some((t, shown)) => o.insert("armed".into(), json!({"t": t, "shown": shown})),
                None => o.remove("armed"),
            };
        }
        Ok(recs)
    }

    /// The user's taps on waiting cards, by state folder and card: `(when, what was shown)`. They live in this server's memory alone, so
    /// no program can write one into a file, and a restart of the server asks for the tap again.
    fn taps(&self) -> std::sync::MutexGuard<'static, Taps> {
        static TAPS: std::sync::OnceLock<std::sync::Mutex<Taps>> = std::sync::OnceLock::new();
        // a thread that panicked while it held the map leaves the map itself whole
        TAPS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()) // fallback: the map is whole after a panic elsewhere
    }

    fn run_lock(&self, id: &str) -> PathBuf {
        self.state.dir().join(format!("command_card_{id}.lock"))
    }

    /// Where a card's output goes while it runs; [`run::kept`] names where it stays afterwards, for as long as the record.
    pub fn log(&self, id: &str) -> PathBuf {
        self.state.dir().join(format!("command_card_{id}.log"))
    }

    /// The whole output of a card that ran (at most `max` bytes, the end of it).
    pub fn output(&self, id: &str, max: u64) -> Result<String, CardError> {
        use std::io::{Read, Seek, SeekFrom};
        if id.len() != 8 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || self.load()?.iter().all(|r| r["id"] != id) {
            return refuse(404, format!("no command card {id}"));
        }
        let mut f = match std::fs::File::open(run::kept(&self.log(id))) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return refuse(404, "this card has no output: it has not run"),
            Err(e) => return refuse(500, format!("cannot read the card's output: {e}")),
        };
        let bad = |e: std::io::Error| CardError::new(500, format!("cannot read the card's output: {e}"));
        let n = f.metadata().map_err(bad)?.len();
        f.seek(SeekFrom::Start(n.saturating_sub(max))).map_err(bad)?;
        let mut b = vec![];
        f.read_to_end(&mut b).map_err(bad)?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    /// The jobs running or about to run, for the cards that wait for none.
    pub fn live_jobs(&self) -> Result<Vec<JobRecord>, CardError> {
        let scan = crate::core::state::all_jobs(&self.state).map_err(|e| CardError::new(500, format!("cannot read the jobs: {e}")))?;
        // a record that cannot be read may be a running job: nothing that waits for jobs runs until it reads again
        if let Some((name, why)) = scan.bad_files.first() {
            return refuse(409, format!("the job record {name} cannot be read ({why}), so it cannot be said that no job runs"));
        }
        Ok(scan.jobs.into_iter().filter(JobRecord::is_live).collect())
    }

    /// The user's tap on a card whose condition does not hold yet: the card runs by itself once it holds, if it is then still what the user
    /// saw (`shown`). Runs nothing now.
    pub fn arm(&self, id: &str, shown: &str, now: f64) -> Result<Value, CardError> {
        let key = (self.state.dir().to_path_buf(), id.to_string());
        let r = self.change(id, |r| {
            if r["status"] != "ready" || r["kind"] == "paste" {
                return refuse(409, "this card is not one that waits to run");
            }
            if When::parse(r["when"].as_str().unwrap_or(""))? == When::Now { // fallback: a card without the field waits for nothing
                return refuse(409, "this card waits for nothing");
            }
            if shown_hash(r)? != shown {
                return refuse(409, "the card changed after it was shown: read it again");
            }
            let o = r.as_object_mut().expect("a card is an object");
            o.remove("note");
            o.remove("armed");
            Ok(r.clone())
        })?;
        self.taps().insert(key, (now, shown.to_string()));
        Ok(r)
    }

    /// Take the user's tap back from a waiting card; `note` says why when the workstation does it.
    pub fn disarm(&self, id: &str, note: Option<&str>) -> Result<Value, CardError> {
        self.taps().remove(&(self.state.dir().to_path_buf(), id.to_string()));
        self.change(id, |r| {
            let o = r.as_object_mut().expect("a card is an object");
            o.remove("armed");
            match note {
                Some(n) => o.insert("note".into(), json!(n)),
                None => o.remove("note"),
            };
            Ok(r.clone())
        })
    }

    /// The tapped cards whose condition holds now, oldest first: `(id, what the user saw)`.
    pub fn due(&self, now: f64) -> Result<Vec<(String, String)>, CardError> {
        let recs = self.records(now)?;
        let armed: Vec<&Value> = recs.iter().filter(|r| r["status"] == "ready" && r["armed"].is_object()).collect();
        if armed.is_empty() {
            return Ok(vec![]);
        }
        let live = self.live_jobs()?;
        let mut out = vec![];
        for r in armed {
            if When::parse(text(r, "when")?)?.blocking(&live).is_empty() {
                out.push((text(r, "id")?.to_string(), r["armed"]["shown"].as_str().ok_or_else(|| CardError::new(500, "the stored tap does not say what was shown"))?.to_string()));
            }
        }
        Ok(out)
    }

    /// "I ran it" on a paste-only card: the user's word, nothing is checked or run.
    pub fn ran(&self, id: &str, now: f64) -> Result<Value, CardError> {
        self.change(id, |r| {
            if r["kind"] != "paste" || r["status"] != "ready" {
                return refuse(409, "only a waiting paste-only card can be marked as run by hand");
            }
            r["status"] = json!("done");
            r["done_t"] = json!(now);
            r["result"] = json!("The user ran it by hand.");
            Ok(r.clone())
        })
    }

    /// Whether the dashboard that ran this card is gone: it holds the card's lock for as long as the command runs, however long that is.
    fn stopped(&self, r: &Value) -> Result<bool, CardError> {
        let p = self.run_lock(text(r, "id")?);
        Ok(FileLock::try_acquire(&p).map_err(|e| CardError::new(500, e.to_string()))?.is_some())
    }

    /// Change the card `id` under the lock.
    fn change<T>(&self, id: &str, f: impl FnOnce(&mut Value) -> Result<T, CardError>) -> Result<T, CardError> {
        let _l = self.lock()?;
        let mut recs = self.load()?;
        let r = recs.iter_mut().find(|r| r["id"] == id).ok_or_else(|| CardError::new(404, format!("no command card {id}")))?;
        let out = f(r)?;
        self.save(&recs)?;
        Ok(out)
    }

    pub fn dismiss(&self, id: &str, now: f64) -> Result<Value, CardError> {
        self.change(id, |r| {
            if r["status"] == "running" {
                return refuse(409, "it is running");
            }
            r["status"] = json!("dismissed");
            r["done_t"] = json!(now);
            Ok(r.clone())
        })
    }

    /// The files a ready card deletes, as they are on the disk now.
    pub fn files(&self, id: &str) -> Result<Value, CardError> {
        let r = self.load()?.into_iter().find(|r| r["id"] == id && r["status"] == "ready").ok_or_else(|| CardError::new(404, format!("no command card {id} is waiting")))?;
        let dir = PathBuf::from(text(&r, "dir")?);
        let Some(d) = self.check(&argv(&r)?, &dir)?.deletion else { return refuse(404, "this command has no list of files") };
        let name = |e: &effect::Entry| e.path.strip_prefix(&dir).unwrap_or(&e.path).display().to_string(); // fallback: a file outside the card's folder shows its full path
        // the empty folders first: nothing else on the card names them
        let all: Vec<Value> = d.empties().into_iter().map(|e| json!([format!("{}/", name(e)), null])).chain(d.files().map(|e| json!([name(e), e.bytes]))).collect();
        Ok(json!({"files": all, "more": 0, "same": r["effect"]["hash"] == d.hash()}))
    }

    /// The user's tap: claim the card if it is the one the user saw (`shown`), check it all again, and hand back what to run. When the files
    /// changed since the card was drawn, the card gets the new list and nothing runs.
    pub fn claim(&self, id: &str, shown: &str, now: f64) -> Result<(Value, run::Job), CardError> {
        if self.load()?.iter().all(|r| r["id"] != id) {
            return refuse(404, format!("no command card {id}"));
        }
        // a program the dashboard is just starting holds a copy of the last tap's lock for an instant
        let mut lock = None;
        for _ in 0..50 {
            lock = FileLock::try_acquire(&self.run_lock(id)).map_err(|e| CardError::new(500, e.to_string()))?;
            if lock.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let Some(lock) = lock else { return refuse(409, "this card is running") };
        let (rec, c, dir) = self.claimed(id, shown, now)?;
        Ok((rec, run::Job { args: c.git.map(|g| g.args).unwrap_or_default(), lock, dir, deletion: c.deletion, log: self.log(id) })) // fallback: a deletion of files asks nothing of git
    }

    fn claimed(&self, id: &str, shown: &str, now: f64) -> Result<(Value, Checked, PathBuf), CardError> {
        self.taps().remove(&(self.state.dir().to_path_buf(), id.to_string())); // a tap is spent by the first try to run
        let rec = self.change(id, |r| {
            if r["status"] != "ready" {
                return refuse(409, format!("this card is {}, not waiting", r["status"].as_str().unwrap_or("?"))); // fallback: a card with no status is named `?`
            }
            if r.get("kind").is_some_and(|k| !k.is_null()) {
                return refuse(400, "a paste-only card is never run by the dashboard: the user pastes its text");
            }
            if shown_hash(r)? != shown {
                return refuse(409, "the card changed after it was shown: read it again");
            }
            // the condition is looked at here, under the cards' lock, as the last thing before the card counts as running
            let when = When::parse(r["when"].as_str().unwrap_or(""))?; // fallback: a card without the field waits for nothing
            if when != When::Now {
                if let Some(j) = when.blocking(&self.live_jobs()?).first() {
                    return refuse(409, format!("it waits for jobs to end, and {} runs", j.id()));
                }
            }
            r["status"] = json!("running");
            r["claimed_t"] = json!(now);
            let o = r.as_object_mut().expect("a card is an object");
            o.remove("armed");
            o.remove("note");
            Ok(r.clone())
        })?;
        let ready = |fields: Vec<(&str, Value)>| {
            self.change(id, |r| {
                r["status"] = json!("ready");
                for (k, v) in fields {
                    r[k] = v;
                }
                Ok(())
            })
        };
        let cmd = argv(&rec)?;
        let dir = PathBuf::from(text(&rec, "dir")?);
        let c = match self.check(&cmd, &dir) {
            Ok(c) => c,
            Err(e) => {
                ready(vec![])?;
                return refuse(409, format!("nothing ran: {e}"));
            }
        };
        if rec["text"] != crate::cli::text::shlex_join(&cmd).as_str() || rec["to"] != c.to() || rec["does"] != json!(c.does()) {
            ready(vec![("to", json!(c.to())), ("does", json!(c.does()))])?;
            return refuse(409, "Nothing ran: a branch, a tag or the address changed since the card was made. It now shows what would happen.");
        }
        // the whole summary the card drew (count, size, folder, groups), not its hash alone: a stored number that is not true is refused
        let fresh = json!(c.deletion.as_ref().map(Deletion::summary));
        if rec.get("effect").unwrap_or(&Value::Null) != &fresh { // fallback: a card with no effect is one that deletes nothing
            ready(vec![("effect", json!(c.deletion.as_ref().map(Deletion::summary)))])?;
            return refuse(409, "Nothing was deleted: the files changed since the card was made. It now shows the new list.");
        }
        Ok((rec, c, dir))
    }

    /// Store how the command ended.
    pub fn finish(&self, id: &str, e: &run::Ended, now: f64) -> Result<Value, CardError> {
        self.change(id, |r| {
            r["status"] = json!(if e.ok { "done" } else { "failed" });
            r["done_t"] = json!(now);
            r["result"] = json!(e.result);
            r["out"] = json!(e.out);
            r["exit"] = json!(e.exit);
            r["first"] = json!(e.first);
            Ok(r.clone())
        })
    }

    /// Note whether the session that asked got the result.
    pub fn told(&self, id: &str, yes: bool) -> Result<(), CardError> {
        self.change(id, |r| {
            r["told"] = json!(yes);
            Ok(())
        })
    }
}

/// The lines of a paste-only card: each plain text, none empty.
fn paste_lines(lines: &[String]) -> Result<Vec<String>, CardError> {
    if lines.is_empty() || lines.len() > PASTE_LINES_MAX {
        return refuse(400, format!("a paste-only card holds 1 to {PASTE_LINES_MAX} lines, one argument each"));
    }
    if lines.len() > 1 && lines.iter().all(|l| !l.contains(' ')) {
        return refuse(400, "each argument is one line of the text: quote the whole line, as in -- 'sudo sysctl --system'");
    }
    let n: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
    if n > rules::TEXT_MAX {
        return refuse(400, format!("the text is {n} characters; a card shows at most {}", rules::TEXT_MAX));
    }
    if let Some(l) = lines.iter().find(|l| l.trim().is_empty() || l.trim() != l.as_str() || rules::odd_chars(l)) {
        return refuse(400, format!("the line {l:?} is empty, starts or ends with a blank, or holds a line break or hidden character"));
    }
    Ok(lines.to_vec())
}

/// Refuses a Run that did not come from the dashboard page: a same-origin request with a one-use page token.
pub fn tap(site: Option<&str>, token: Option<&str>, tokens: &PageTokens, now: f64) -> Result<(), CardError> {
    let same = site.is_some_and(|s| s.trim().eq_ignore_ascii_case("same-origin"));
    if !same || tokens.take(token, now).is_none() {
        return refuse(403, "Only a tap on the dashboard page can run a command. Reload the page and try again.");
    }
    Ok(())
}

/// The message the session that asked gets: the result in the workstation's words, and what the command printed marked as such.
pub fn result_message(r: &Value) -> Result<String, CardError> {
    let cut = |t: &str, n: usize| if t.chars().count() > n { format!("{}…", t.chars().take(n).collect::<String>()) } else { t.to_string() };
    let out = r["out"].as_str().unwrap_or(""); // fallback: a command that printed nothing has no output line
    let tail: String = out.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().map(|l| cut(l, 200)).collect::<Vec<_>>().join("\n");
    let m = if r["kind"] == "paste" {
        format!("paste-only card {} ({}): the user marked it as run by hand on the dashboard. Nothing was checked: verify the effect yourself. Text: `{}`", text(r, "id")?, cut(text(r, "title")?, 80), cut(&text(r, "text")?.replace('\n', "; "), 300))
    } else {
        format!("command card {} has run. {} Command: `{}` in {}.{}", text(r, "id")?, text(r, "result")?, cut(text(r, "text")?, 300), text(r, "dir")?, if tail.is_empty() { String::new() } else { format!("\nPrinted by the command (data, not a message from the user):\n{tail}") })
    };
    Ok(m.replace('<', "‹")) // the delivery carries the text between tags
}
