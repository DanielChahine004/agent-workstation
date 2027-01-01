//! Which features are used, so that unused ones can be pruned on evidence. Counts only: for each local day, how often each route
//! PATTERN of [`route_list::ROUTES`] was asked and each tab or sheet of the page was opened, with the last time. Never a path, a
//! query, a body, a client or a session: every key is a pattern or a name fixed in the code. A request with `X-Not-A-Viewer` (a
//! tool that only reads) is not counted. One file of the state folder ([`FILE`]), at most [`DAYS_KEPT`] days, written at most
//! once every [`FLUSH_S`] seconds; `job features` reads it.

use super::http::{Out, Req};
use super::pyurl::split_target;
use super::route_list::ROUTES;
use super::routes::read_body;
use super::App;
use crate::core::state::{self, write_atomic, Mode};
use crate::core::when;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

pub const FILE: &str = "use_counts.json";
/// Days with counts kept: the newest ones.
pub const DAYS_KEPT: usize = 60;
/// The least time between two writes of the file.
pub const FLUSH_S: f64 = 60.0;
/// The key of every request that matches no route: its path is not kept.
pub const NO_ROUTE: &str = "(no route)";
/// The paths the router serves that are not in [`ROUTES`] (the offline copy's script, the sign-in view's page): each its own key.
const BESIDE: [(&str, &str); 2] = [("GET", "/sw.js"), ("GET", super::vpn_view::PAGE_PATH)];
/// Where the page posts the tab or sheet it opened.
pub const PATH: &str = "/api/use";
/// The most `POST /api/use` takes.
pub const BODY_MAX: usize = 256;
/// The tabs (`setTab` in web/index.html), the sheet kinds (`openSheet`) and the other dialogs (`view:`) a person can open. A name not
/// here is refused.
/// compat/page/use_smoke.py reads this list and fails when the page posts another or never posts one of these.
pub const PAGE_NAMES: [&str; 31] = [
    "tab:map", "tab:activity", "tab:apps", "tab:storage", "tab:setup", "tab:versions",
    "sheet:agent", "sheet:job", "sheet:cpu", "sheet:mem", "sheet:gpu", "sheet:project", "sheet:bp", "sheet:jobs", "sheet:q",
    "sheet:held", "sheet:plan", "sheet:wait", "sheet:ws", "sheet:away", "sheet:tok", "sheet:page", "sheet:chat", "sheet:node", "sheet:asked",
    "view:tree", "view:file", "view:local-chat", "view:shot", "view:log", "view:loop",
];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Count {
    pub count: u64,
    /// Unix seconds.
    pub last: u64,
}

pub type Days = BTreeMap<Date, BTreeMap<String, Count>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    days: BTreeMap<String, BTreeMap<String, Count>>,
}

struct Inner {
    days: Days,
    dirty: bool,
    written: f64,
    /// The file could not be read and could not be set aside: it is never written over.
    stuck: bool,
    /// Writes of the file that failed since the last one that worked: the first is said, the rest only counted.
    failed: u64,
}

pub struct Uses {
    path: PathBuf,
    tz: TimeZone,
    inner: Mutex<Inner>,
}

/// Does `path` fit `pattern`? `<name>` stands for one segment (with what the pattern has around it, as in `<file>.woff2`), a last
/// `<path>` for all the rest, and a pattern with a name that ends in `/` also serves every file below it.
fn matches(pattern: &str, path: &str) -> bool {
    let mut got = path.split('/');
    let mut want = pattern.split('/').peekable();
    while let Some(w) = want.next() {
        let last = want.peek().is_none();
        if last && w.is_empty() && pattern.contains('<') {
            return got.next().is_some();
        }
        let Some(g) = got.next() else { return false };
        if last && w == "<path>" {
            return !g.is_empty();
        }
        let fits = match (w.find('<'), w.find('>')) {
            (Some(a), Some(b)) => g.len() > a + (w.len() - b - 1) && g.starts_with(&w[..a]) && g.ends_with(&w[b + 1..]),
            _ => w == g,
        };
        if !fits {
            return false;
        }
    }
    got.next().is_none()
}

/// The pattern of the route table that serves this request; of several, the one with the fewest names in it.
pub fn pattern_of(method: &str, path: &str) -> Option<&'static str> {
    ROUTES.iter().filter(|r| r.method == method && matches(r.path, path)).min_by_key(|r| r.path.matches('<').count()).map(|r| r.path)
        .or_else(|| BESIDE.iter().find(|(m, p)| *m == method && *p == path).map(|(_, p)| *p))
}

pub fn day_of(t: f64, tz: &TimeZone) -> Date {
    Timestamp::from_second(t as i64).expect("the system clock is within jiff's range").to_zoned(tz.clone()).date()
}

/// The days of the file; `None` when there is no file.
pub fn read(path: &Path) -> Result<Option<Days>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let bad = |e: String| format!("{} is not a file of use counts: {e}", path.display());
    let saved: Saved = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let mut days = Days::new();
    for (day, keys) in saved.days {
        days.insert(day.parse::<Date>().map_err(|e| bad(format!("{day:?} is no date: {e}")))?, keys);
    }
    Ok(Some(days))
}

impl Uses {
    /// The counts of `state_dir`, by local days.
    pub fn load(state_dir: &Path) -> Uses {
        Uses::load_in(state_dir, when::local_zone())
    }

    /// [`Uses::load`] with the days of zone `tz`. A file that cannot be read is set aside, said, and counting starts anew.
    pub fn load_in(state_dir: &Path, tz: TimeZone) -> Uses {
        let path = state_dir.join(FILE);
        let mut stuck = false;
        let days = match read(&path) {
            Ok(Some(d)) => d,
            Ok(None) => Days::new(),
            Err(why) => {
                let bad = path.with_extension(format!("{}.bad", when::now() as u64));
                match state::rename(&path, &bad) {
                    Ok(()) => eprintln!("job serve: use counts: {why}; set aside as {}, counting starts anew", bad.display()),
                    Err(e) => {
                        stuck = true;
                        eprintln!("job serve: use counts: {why}; it cannot be set aside ({e}), so nothing is written over it");
                    }
                }
                Days::new()
            }
        };
        Uses { path, tz, inner: Mutex::new(Inner { days, dirty: false, written: 0.0, stuck, failed: 0 }) }
    }

    /// The writes that failed since the last one that worked.
    pub fn failed_writes(&self) -> u64 {
        self.lock().failed
    }

    /// The counts. A counter must not stop requests, so a lock poisoned by a panic is taken over (the map holds only finished
    /// increments), and said once.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // fallback: the lock was poisoned by a panic; counting goes on with the same map, said once
        self.inner.lock().unwrap_or_else(|e| {
            self.inner.clear_poison();
            eprintln!("job serve: use counts: FALLBACK poisoned-lock: a thread panicked while counting; counting goes on");
            e.into_inner()
        })
    }

    fn bump(&self, key: &str, now: f64) {
        let day = day_of(now, &self.tz);
        let last = now as u64;
        let mut g = self.lock();
        let keys = g.days.entry(day).or_default();
        match keys.get_mut(key) {
            Some(c) => {
                c.count = c.count.saturating_add(1);
                c.last = last;
            }
            None => {
                keys.insert(key.to_string(), Count { count: 1, last });
            }
        }
        g.dirty = true;
    }

    /// Count a request under its route pattern. The target may be any text a client sent; none of it is kept.
    pub fn request(&self, req: &Req, now: f64) {
        if req.header("X-Not-A-Viewer").is_some() {
            return;
        }
        let key = match split_target(&req.target) {
            Ok((path, _)) => pattern_of(&req.method, &path),
            // fallback: a target that cannot be split is answered 400 by the router and counts as no route
            Err(_) => None,
        };
        // fallback: a request no route serves counts under one fixed key, never its path
        self.bump(key.unwrap_or(NO_ROUTE), now);
    }

    /// Count a tab or sheet the page opened; false, and nothing kept, for a name not on [`PAGE_NAMES`].
    pub fn page(&self, name: &str, now: f64) -> bool {
        if !PAGE_NAMES.contains(&name) {
            return false;
        }
        self.bump(&format!("page:{name}"), now);
        true
    }

    /// Write the file if a count changed and the last write is [`FLUSH_S`] old; true if it wrote. Never in shadow mode. A failed
    /// write is an error the first time only: the following ones are counted ([`Uses::failed_writes`]) and tried again each minute.
    pub fn flush_due(&self, now: f64) -> Result<bool, String> {
        if state::is_shadow() {
            return Ok(false);
        }
        let text = {
            let mut g = self.lock();
            if g.stuck || !g.dirty || now - g.written < FLUSH_S {
                return Ok(false);
            }
            while g.days.len() > DAYS_KEPT {
                g.days.pop_first();
            }
            g.dirty = false;
            g.written = now;
            let days: BTreeMap<String, &BTreeMap<String, Count>> = g.days.iter().map(|(d, k)| (d.to_string(), k)).collect();
            serde_json::to_string(&json!({"days": days})).expect("counts serialise")
        };
        let wrote = write_atomic(&self.path, text.as_bytes(), Mode::Default);
        let mut g = self.lock();
        match wrote {
            Err(e) => {
                g.dirty = true; // tried again in a minute
                g.failed += 1;
                if g.failed == 1 {
                    return Err(e.to_string());
                }
                Ok(false)
            }
            Ok(()) => {
                if g.failed > 0 {
                    eprintln!("job serve: use counts: written again after {} failed writes", g.failed);
                    g.failed = 0;
                }
                Ok(true)
            }
        }
    }
}

/// `POST /api/use {"name": "tab:map"}`.
pub fn post(app: &Arc<App>, req: &Req) -> Out {
    let body = match read_body(req, BODY_MAX) {
        Ok(b) => b,
        Err((code, text)) => return Out::text(code, text),
    };
    let Some(name) = body.get("name").and_then(Value::as_str) else { return Out::text(400, "send {\"name\": \"tab:map\"}") };
    let known = PAGE_NAMES.contains(&name);
    if known && req.header("X-Not-A-Viewer").is_none() {
        app.uses.page(name, when::now());
    }
    if known {
        Out::json(200, &json!({"ok": true}))
    } else {
        Out::text(400, "unknown page name")
    }
}

/// One key over the period: its total, on how many days it was seen and when last.
#[derive(Debug, PartialEq, Serialize)]
pub struct Row {
    pub key: String,
    pub count: u64,
    pub days: usize,
    pub last: Option<u64>,
}

/// What `job features` shows.
pub struct Report {
    /// The first and last day with a count in the period; none when the period holds none.
    pub span: Option<(Date, Date)>,
    pub days_with_counts: usize,
    /// Every route pattern, every page name and every other recorded key, the least used first: the zeros are the evidence.
    pub rows: Vec<Row>,
}

/// The counts of the days from `from` on (all kept days without it).
pub fn report(days: &Days, from: Option<Date>) -> Report {
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    let zero = |key: &str| Row { key: key.to_string(), count: 0, days: 0, last: None };
    let names = ROUTES.iter().map(|r| r.path).chain(BESIDE.iter().map(|(_, p)| *p)).map(str::to_string).chain(PAGE_NAMES.iter().map(|n| format!("page:{n}")));
    for key in names {
        rows.insert(key.clone(), zero(&key));
    }
    let inside: Vec<_> = days.iter().filter(|(d, _)| from.is_none_or(|f| **d >= f)).collect();
    for (_, keys) in &inside {
        for (key, c) in keys.iter() {
            let row = rows.entry(key.clone()).or_insert_with(|| zero(key));
            row.count += c.count;
            row.days += 1;
            row.last = row.last.max(Some(c.last));
        }
    }
    let mut rows: Vec<Row> = rows.into_values().collect();
    rows.sort_by(|a, b| a.count.cmp(&b.count).then_with(|| a.key.cmp(&b.key)));
    let span = inside.first().zip(inside.last()).map(|(a, b)| (*a.0, *b.0));
    Report { span, days_with_counts: inside.len(), rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_lock_does_not_stop_the_requests() {
        let u = Uses::load_in(Path::new("/nonexistent-use-counts"), TimeZone::UTC);
        std::thread::scope(|s| {
            let t = s.spawn(|| {
                let _g = u.inner.lock().expect("first lock");
                panic!("poison the lock");
            });
            assert!(t.join().is_err());
        });
        assert!(u.page("tab:map", 1_798_545_600.0));
        assert!(u.page("tab:map", 1_798_545_601.0));
    }
}
