//! The field probe: the page times itself where it is used and posts one small summary a minute (`POST /api/probe`); `job
//! perf-probe` reads the record. Only numbers, booleans and fixed labels are taken: every struct refuses unknown fields, tab,
//! route and connection names come from lists fixed here, and the one string, the page's build stamp, is empty or the 40 hex
//! digits the server writes into the page. A summary is kept as parsed, with the server's receive time, as one line of
//! [`FILE`] in the state folder: the newest [`DAYS_KEPT`] days and at most [`FILE_MAX`] bytes. A request with `X-Not-A-Viewer`
//! is checked and not kept, as the use counter treats it.

use super::http::{Out, Req};
use super::usecount::day_of;
use super::App;
use crate::core::state::{self, write_atomic, Mode};
use crate::core::when;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub const FILE: &str = "perf_probe.jsonl";
/// Where the page posts a summary.
pub const PATH: &str = "/api/probe";
/// The most `POST /api/probe` takes.
pub const BODY_MAX: usize = 4096;
/// Days a line is kept.
pub const DAYS_KEPT: u64 = 14;
/// The most bytes the file holds.
pub const FILE_MAX: u64 = 5_000_000;
/// What a file over [`FILE_MAX`] is cut to, so that it is not rewritten at every append.
const TRIM_TO: usize = 4_500_000;
/// The longest a file goes without a look at the age of its lines.
const TRIM_EVERY_S: f64 = 86_400.0;
/// The length of one burst of animation frames (`BURST` in web/index.html).
const BURST_S: f64 = 1.0;
/// The tabs (`setTab` in web/index.html). compat/page/probe_smoke.py reads these three lists.
pub const TABS: [&str; 6] = ["map", "activity", "apps", "storage", "setup", "versions"];
/// The routes whose polls are told apart; every other `/api/` request is "other".
pub const ROUTE_KEYS: [&str; 7] = ["/api/status", "/api/commands", "/api/cluster/nodes", "/api/storage", "/api/session-go", "/api/voice-acts", "other"];
/// `navigator.connection.effectiveType`.
pub const NETS: [&str; 4] = ["slow-2g", "2g", "3g", "4g"];
/// The frame-gap buckets, ms.
pub const BUCKETS: [&str; 6] = ["<20", "20-33", "33-50", "50-100", "100-250", ">=250"];
const COUNT_MAX: u64 = 1_000_000;
const MS_MAX: u64 = 10_000_000;
const SECONDS_MAX: f64 = 3600.0;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    w: u32,
    h: u32,
    dpr: f64,
    /// Opened as an installed app, not in a browser tab.
    app: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mem: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    net: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rtt: Option<u32>,
}

/// One tab in one summary. Each pair is (at rest, within 2 s after an input).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabSum {
    rest_s: f64,
    active_s: f64,
    /// Long tasks: count, ms. Absent where the browser does not report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    long: Option<[[u32; 2]; 2]>,
    /// Long animation frames: count, ms, blocking ms, ms from render start to the end. Absent where unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loaf: Option<[[u32; 4]; 2]>,
    /// Gaps between animation frames in this minute's burst at rest, by [`BUCKETS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frames: Option<[u32; 6]>,
    /// CSS animations running at the end of the burst.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anims: Option<u32>,
}

/// One route's polls: count, bytes received, median and 95th percentile ms, failures.
#[derive(Debug, Serialize, Deserialize)]
pub struct Poll(u32, u64, u32, u32, u32);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    v: u32,
    build: String,
    visible_s: f64,
    ctx: Context,
    #[serde(deserialize_with = "once_each")]
    tabs: BTreeMap<String, TabSum>,
    #[serde(deserialize_with = "once_each")]
    polls: BTreeMap<String, Poll>,
    /// Sends of earlier summaries that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lost: Option<u32>,
}

/// One line of the file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    /// Unix seconds, the server's receive time.
    pub t: u64,
    pub s: Summary,
}

/// A map in which each key comes once; serde's own map keeps the last of two without a word.
fn once_each<'de, D: Deserializer<'de>, V: Deserialize<'de>>(d: D) -> Result<BTreeMap<String, V>, D::Error> {
    struct Once<V>(PhantomData<V>);
    impl<'de, V: Deserialize<'de>> Visitor<'de> for Once<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a map with each key once")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = map.next_entry::<String, V>()? {
                if out.insert(k, v).is_some() {
                    return Err(A::Error::custom("a key twice"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Once(PhantomData))
}

fn within(what: &str, x: f64, max: f64) -> Result<(), String> {
    if x.is_finite() && (0.0..=max).contains(&x) {
        Ok(())
    } else {
        Err(format!("{what} is not within 0 to {max}"))
    }
}

fn whole(what: &str, x: u64, max: u64) -> Result<(), String> {
    if x <= max {
        Ok(())
    } else {
        Err(format!("{what} is over {max}"))
    }
}

/// The summary in `body`; an error for anything else.
pub fn parse(body: &[u8]) -> Result<Summary, String> {
    if body.len() > BODY_MAX {
        return Err(format!("over {BODY_MAX} bytes"));
    }
    // serde's own message quotes what the client sent (an unknown field's name, a string where a number belongs): only the place is said
    let s: Summary = serde_json::from_slice(body).map_err(|e| format!("not the summary's JSON, at line {} column {}", e.line(), e.column()))?;
    if s.v != 1 {
        return Err("v is not 1".into());
    }
    if !(s.build.is_empty() || (s.build.len() == 40 && s.build.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))) {
        return Err("build is not a build stamp".into());
    }
    within("visible_s", s.visible_s, SECONDS_MAX)?;
    let c = &s.ctx;
    whole("w", c.w.into(), 100_000)?;
    whole("h", c.h.into(), 100_000)?;
    within("dpr", c.dpr, 16.0)?;
    if let Some(n) = c.cores {
        whole("cores", n.into(), 4096)?;
    }
    if let Some(m) = c.mem {
        within("mem", m, 4096.0)?;
    }
    if let Some(n) = &c.net {
        if !NETS.contains(&n.as_str()) {
            return Err("unknown net".into());
        }
    }
    if let Some(r) = c.rtt {
        whole("rtt", r.into(), MS_MAX)?;
    }
    for (name, t) in &s.tabs {
        if !TABS.contains(&name.as_str()) {
            return Err("unknown tab".into());
        }
        within("rest_s", t.rest_s, SECONDS_MAX)?;
        within("active_s", t.active_s, SECONDS_MAX)?;
        if let Some(long) = t.long {
            for [n, ms] in long {
                whole("long count", n.into(), COUNT_MAX)?;
                whole("long ms", ms.into(), MS_MAX)?;
            }
        }
        if let Some(loaf) = t.loaf {
            for [n, dur, block, render] in loaf {
                whole("loaf count", n.into(), COUNT_MAX)?;
                for ms in [dur, block, render] {
                    whole("loaf ms", ms.into(), MS_MAX)?;
                }
            }
        }
        if let Some(frames) = t.frames {
            for n in frames {
                whole("frames", n.into(), COUNT_MAX)?;
            }
        }
        if let Some(n) = t.anims {
            whole("anims", n.into(), COUNT_MAX)?;
        }
    }
    for (name, p) in &s.polls {
        if !ROUTE_KEYS.contains(&name.as_str()) {
            return Err("unknown route".into());
        }
        whole("poll count", p.0.into(), COUNT_MAX)?;
        whole("poll bytes", p.1, 1_000_000_000_000)?;
        whole("poll p50", p.2.into(), MS_MAX)?;
        whole("poll p95", p.3.into(), MS_MAX)?;
        whole("poll failures", p.4.into(), COUNT_MAX)?;
    }
    if let Some(n) = s.lost {
        whole("lost", n.into(), COUNT_MAX)?;
    }
    Ok(s)
}

/// Why a summary was not kept.
#[derive(Debug)]
pub enum Refusal {
    /// The body is no summary.
    Bad(String),
    /// The file could not be written.
    Failed(String),
}

pub struct Probe {
    path: PathBuf,
    /// Held while the file is written.
    file: Mutex<FileState>,
}

#[derive(Default)]
struct FileState {
    /// When the age of the lines was last looked at (Unix seconds).
    trimmed: f64,
    /// Trims that failed since the start.
    failed_trims: u64,
}

/// Whether the file of `len` bytes ends inside a line: a write cut by a crash, to which the next line must not be glued.
fn torn(path: &Path, len: u64) -> std::io::Result<bool> {
    if len == 0 {
        return Ok(false);
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::End(-1))?;
    let mut last = [0u8];
    f.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

fn size_of(path: &Path) -> Result<u64, Refusal> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.len()),
        // fallback: no file yet holds no bytes
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(Refusal::Failed(format!("cannot stat {}: {e}", path.display()))),
    }
}

impl Probe {
    pub fn new(state_dir: &Path) -> Probe {
        Probe { path: state_dir.join(FILE), file: Mutex::new(FileState::default()) }
    }

    /// The trims that failed since the start.
    pub fn failed_trims(&self) -> u64 {
        // fallback: a lock poisoned by a panic guards only a time and a count, both still usable
        self.file.lock().unwrap_or_else(PoisonError::into_inner).failed_trims
    }

    /// Check `body` and append it as one line received at `now`. Nothing is written in shadow mode. The file is trimmed before
    /// the append, so it never holds more than [`FILE_MAX`] bytes: when the trim fails and there is no room, the summary is not kept.
    pub fn record(&self, body: &[u8], now: f64) -> Result<(), Refusal> {
        let s = parse(body).map_err(Refusal::Bad)?;
        if state::is_shadow() {
            return Ok(());
        }
        let mut line = serde_json::to_string(&Line { t: now as u64, s }).map_err(|e| Refusal::Failed(e.to_string()))?;
        line.push('\n');
        // fallback: a lock poisoned by a panic guards only a time and a count, both still usable
        let mut g = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let len = size_of(&self.path)?;
        let full = len + line.len() as u64 > FILE_MAX;
        if len > 0 && (full || now - g.trimmed >= TRIM_EVERY_S) {
            match trim(&self.path, now, line.len()) {
                Ok(()) => g.trimmed = now,
                Err(why) => {
                    g.failed_trims += 1;
                    let n = g.failed_trims;
                    eprintln!("job serve: probe record: FALLBACK probe-trim ({n} so far): {why}");
                    if full {
                        return Err(Refusal::Failed(format!("the file is full and cannot be trimmed: {why}")));
                    }
                }
            }
        }
        let len = size_of(&self.path)?;
        if torn(&self.path, len).map_err(|e| Refusal::Failed(format!("cannot read {}: {e}", self.path.display())))? {
            line.insert(0, '\n');
        }
        state::append(&self.path, line.as_bytes()).map_err(|e| Refusal::Failed(e.to_string()))
    }
}

/// The lines of `bytes` that parse, each with its text, and the number that do not.
fn lines_of(bytes: &[u8]) -> (Vec<(Line, &[u8])>, usize) {
    let (mut good, mut bad) = (Vec::new(), 0);
    for raw in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<Line>(raw) {
            Ok(l) => good.push((l, raw)),
            Err(e) => {
                if bad == 0 {
                    eprintln!("job: probe record: an unreadable line is left out: {e}");
                }
                bad += 1;
            }
        }
    }
    (good, bad)
}

/// Rewrite the file without the lines older than [`DAYS_KEPT`] days and, when `incoming` more bytes would take it over
/// [`FILE_MAX`], without its oldest ones.
fn trim(path: &Path, now: f64, incoming: usize) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let (lines, bad) = lines_of(&bytes);
    let oldest = (now as u64).saturating_sub(DAYS_KEPT * 86_400);
    let kept: Vec<&[u8]> = lines.iter().filter(|(l, _)| l.t >= oldest).map(|(_, raw)| *raw).collect();
    let mut size: usize = kept.iter().map(|l| l.len() + 1).sum();
    let mut from = 0;
    if (size + incoming) as u64 > FILE_MAX {
        while size > TRIM_TO && from < kept.len() {
            size -= kept[from].len() + 1;
            from += 1;
        }
    }
    if from == 0 && kept.len() == lines.len() && bad == 0 && size == bytes.len() {
        return Ok(());
    }
    if bad > 0 {
        eprintln!("job: probe record: {bad} unreadable lines removed from {}", path.display());
    }
    let mut out = Vec::with_capacity(size);
    for l in &kept[from..] {
        out.extend_from_slice(l);
        out.push(b'\n');
    }
    write_atomic(path, &out, Mode::Default).map_err(|e| e.to_string())
}

/// `POST /api/probe`.
pub fn post(app: &Arc<App>, req: &Req) -> Out {
    let Some(n) = req.content_length else { return Out::text(400, "length required") };
    if n > BODY_MAX {
        return Out::text(400, "too large");
    }
    let done = if req.header("X-Not-A-Viewer").is_some() {
        parse(&req.body).map(|_| ()).map_err(Refusal::Bad)
    } else {
        app.probe.record(&req.body, when::now())
    };
    match done {
        Ok(()) => Out::json(200, &json!({"ok": true})),
        Err(Refusal::Bad(why)) => Out::text(400, &format!("not a probe summary: {why}")),
        Err(Refusal::Failed(why)) => {
            eprintln!("job serve: probe record: {why}");
            Out::text(500, "the summary was not kept")
        }
    }
}

/// The lines of the file and the number that could not be read; `None` when there is no file.
pub fn read(path: &Path) -> Result<Option<(Vec<Line>, usize)>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let (lines, bad) = lines_of(&bytes);
    Ok(Some((lines.into_iter().map(|(l, _)| l).collect(), bad)))
}

/// One tab at rest over a day and build.
#[derive(Debug, Serialize)]
pub struct TabRow {
    pub rest_s: f64,
    /// Long-task ms per visible second at rest; none where no summary reports them. The next two likewise.
    pub long_ms_per_s: Option<f64>,
    pub loaf_ms_per_s: Option<f64>,
    pub blocking_ms_per_s: Option<f64>,
    pub bursts: u32,
    /// The share of the bursts' frame gaps in each of [`BUCKETS`], and the frames per second they come to.
    pub frame_shares: Option<[f64; 6]>,
    pub fps: Option<f64>,
    /// The median of the running animations over the bursts.
    pub animations: Option<f64>,
}

/// One route over a day and build.
#[derive(Debug, Serialize)]
pub struct PollRow {
    pub per_min: f64,
    pub bytes_per_min: f64,
    /// The median over the summaries of each one's median and 95th percentile.
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub bad: u64,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub day: String,
    pub build: String,
    pub visible_min: f64,
    pub summaries: usize,
    pub lost: u64,
    pub tabs: BTreeMap<String, TabRow>,
    pub polls: BTreeMap<String, PollRow>,
}

fn median(mut v: Vec<u32>) -> Option<f64> {
    v.sort_unstable();
    let n = v.len();
    (n > 0).then(|| (f64::from(v[(n - 1) / 2]) + f64::from(v[n / 2])) / 2.0)
}

#[derive(Default)]
struct TabAcc {
    rest_s: f64,
    long: (u64, f64),
    loaf: (u64, u64, f64),
    frames: [u64; 6],
    bursts: u32,
    anims: Vec<u32>,
    has_long: bool,
    has_loaf: bool,
}

#[derive(Default)]
struct PollAcc {
    n: u64,
    bytes: u64,
    bad: u64,
    p50: Vec<u32>,
    p95: Vec<u32>,
}

/// The record of the days from `from` on (all of it without), by day of zone `tz` and build, oldest day first.
pub fn report(lines: &[Line], from: Option<Date>, tz: &TimeZone) -> Vec<Group> {
    let mut by: BTreeMap<(Date, &str), Vec<&Summary>> = BTreeMap::new();
    for l in lines {
        let day = day_of(l.t as f64, tz);
        if from.is_none_or(|f| day >= f) {
            by.entry((day, l.s.build.as_str())).or_default().push(&l.s);
        }
    }
    by.into_iter().map(|((day, build), list)| group(day, build, &list)).collect()
}

fn group(day: Date, build: &str, list: &[&Summary]) -> Group {
    let visible_min = list.iter().map(|s| s.visible_s).sum::<f64>() / 60.0;
    let mut tabs: BTreeMap<&str, TabAcc> = BTreeMap::new();
    let mut polls: BTreeMap<&str, PollAcc> = BTreeMap::new();
    for s in list {
        for (name, t) in &s.tabs {
            let a = tabs.entry(name).or_default();
            a.rest_s += t.rest_s;
            if let Some([[_, ms], _]) = t.long {
                a.has_long = true;
                a.long.0 += u64::from(ms);
                a.long.1 += t.rest_s;
            }
            if let Some([[_, dur, block, _], _]) = t.loaf {
                a.has_loaf = true;
                a.loaf.0 += u64::from(dur);
                a.loaf.1 += u64::from(block);
                a.loaf.2 += t.rest_s;
            }
            if let Some(f) = t.frames {
                a.bursts += 1;
                for (sum, n) in a.frames.iter_mut().zip(f) {
                    *sum += u64::from(n);
                }
            }
            a.anims.extend(t.anims);
        }
        for (name, p) in &s.polls {
            let a = polls.entry(name).or_default();
            a.n += u64::from(p.0);
            a.bytes += p.1;
            a.bad += u64::from(p.4);
            a.p50.push(p.2);
            a.p95.push(p.3);
        }
    }
    let rate = |has: bool, ms: u64, s: f64| (has && s > 0.0).then(|| ms as f64 / s);
    let tabs = tabs
        .into_iter()
        .map(|(name, a)| {
            let gaps: u64 = a.frames.iter().sum();
            let row = TabRow {
                rest_s: a.rest_s,
                long_ms_per_s: rate(a.has_long, a.long.0, a.long.1),
                loaf_ms_per_s: rate(a.has_loaf, a.loaf.0, a.loaf.2),
                blocking_ms_per_s: rate(a.has_loaf, a.loaf.1, a.loaf.2),
                bursts: a.bursts,
                frame_shares: (gaps > 0).then(|| a.frames.map(|n| n as f64 / gaps as f64)),
                fps: (a.bursts > 0).then(|| gaps as f64 / (BURST_S * f64::from(a.bursts))),
                animations: median(a.anims),
            };
            (name.to_string(), row)
        })
        .collect();
    let per_min = |x: u64| if visible_min > 0.0 { x as f64 / visible_min } else { 0.0 };
    let polls = polls
        .into_iter()
        .filter_map(|(name, a)| {
            let row = PollRow { per_min: per_min(a.n), bytes_per_min: per_min(a.bytes), p50_ms: median(a.p50)?, p95_ms: median(a.p95)?, bad: a.bad };
            Some((name.to_string(), row))
        })
        .collect();
    Group { day: day.to_string(), build: build.to_string(), visible_min, summaries: list.len(), lost: list.iter().filter_map(|s| s.lost).map(u64::from).sum(), tabs, polls }
}
