//! How long the VPN has been up (config `[vpn]`, status key `vpn`), for renewing it in time.
//!
//! Flow: a thread of `job serve` asks the Windows Python (the one the drive scans use) once a minute for the start time of the
//! tunnel program and/or whether its interface is connected (`assets/vpnprobe.py`, read only), and keeps the current session and
//! the last 50 finished ones in `<state>/vpn.json`. A status request only reads what the thread last saw. A reading that failed or
//! grew old is `unknown` with its reason, never "up".
//!
//! A reading also gives the notices (`vpn.notices` of the status): one when `vpn_warn_before` is left to `[vpn] limit`, once per
//! connection, and one when the VPN goes from up to down. The chat shows them (`web::docs::chat`) and the push add-on sends each once
//! (`push::notify`). While it is down and cluster jobs wait, the status `waiting` list holds one item (`web::docs`).
//!
//! With `[vpn] reconnect_cmd` the status holds `reconnect` (whether the button is due, and the helper's last line), the same thread
//! asks the helper for its status once a minute, and a run number that grew is one more notice (`web::vpn_reconnect`).

use super::machine::SystemScanner;
use super::vpn_reconnect::{Failure, Reconnect, RunStatus};
use super::vpn_view::Views;
use crate::core::config::{Config, VpnConfig};
use crate::core::state::{write_atomic, Mode};
use crate::core::when::{format_in, local_zone};
use crate::core::{Error, Result};
use crate::run::proc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// Seconds between two readings.
pub const EVERY_S: f64 = 60.0;
/// A reading, or the saved session, older than this says nothing about now.
pub const STALE_S: f64 = 180.0;
/// Finished sessions kept.
const KEEP: usize = 50;
/// Notices kept.
const KEEP_NOTICES: usize = 10;
const LIMIT: Duration = Duration::from_secs(30);
const SCRIPT: &str = include_str!("../../assets/vpnprobe.py");

/// What one look at Windows found; a field is filled only when the config asks for it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// Unix seconds; null when no such process runs.
    #[serde(default)]
    process_start: Option<f64>,
    #[serde(default)]
    interface_up: Option<bool>,
}

/// The VPN as one reading shows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seen {
    Down,
    /// `start`: when the connection began, when the process tells it.
    Up { start: Option<f64> },
}

/// What a probe means under the config; the error is the reason for `unknown`.
pub fn judge(cfg: &VpnConfig, p: &Probe) -> std::result::Result<Seen, String> {
    let up = match (&cfg.interface, p.interface_up) {
        (Some(_), None) => return Err("the reading has no interface state".into()),
        (Some(_), Some(up)) => up,
        (None, _) => p.process_start.is_some(),
    };
    match (up, &cfg.process, p.process_start) {
        (false, ..) => Ok(Seen::Down),
        (true, Some(name), None) => Err(format!("the interface is connected but no process {name:?} runs")),
        (true, _, start) => Ok(Seen::Up { start }),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    up: bool,
    since: f64,
    /// `since` is when it began; false when it is only when the server first saw it so.
    exact: bool,
    /// The last good reading.
    seen: f64,
    /// The warning before the cut was given for this connection.
    #[serde(default)]
    warned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    /// The limit is near.
    Warn,
    /// It went from up to down.
    Drop,
    /// The helper counts a new sign-in run.
    Started,
    /// The live view of the sign-in page was opened.
    View,
}

/// One line for the user, made at `t`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub kind: NoticeKind,
    pub t: f64,
    pub text: String,
}

/// What the notices are judged by.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub limit_s: Option<f64>,
    pub warn_before_s: f64,
}

/// Whole minutes as the notices write them: `45 min`, `10 h`, `9 h 05`.
fn hm(min: i64) -> String {
    match (min / 60, min % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m:02}"),
    }
}

fn minutes(s: f64) -> i64 {
    (s / 60.0).round() as i64
}

/// The line for a connection `p` that is found down at `now`.
fn dropped(p: &Session, now: f64) -> String {
    let clock = |t: f64| format_in(t, &local_zone(), "%H:%M").expect("the time of a reading is in range");
    if now - p.seen > STALE_S {
        // the drop itself was not seen
        return format!("The cluster VPN is down; it was last seen up at {}.", clock(p.seen));
    }
    let at_least = if p.exact { "" } else { "at least " };
    format!("The cluster VPN dropped at {} after {at_least}{}.", clock(now), hm(minutes(now - p.since)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finished {
    start: f64,
    end: f64,
    length_s: f64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Record {
    session: Option<Session>,
    history: Vec<Finished>,
    #[serde(default)]
    notices: Vec<Notice>,
    /// The helper's run number last seen.
    #[serde(default)]
    run: Option<u64>,
}

impl Record {
    /// Take in the helper's line read at `now`; true when the run number changed. A number that grew is told of once; the first one
    /// ever seen only when its run is still going.
    pub fn take_run(&mut self, st: &RunStatus, now: f64) -> bool {
        let prev = self.run;
        if prev == Some(st.run) {
            return false;
        }
        let running = st.state.is_live();
        // fallback: with no number seen before, only a run still going is news
        if prev.map_or(running, |p| st.run > p) {
            // while it runs the helper's `since` is when it began; after, only the time it was seen is left
            let began = if running { st.since } else { now };
            // fallback: a start time the helper gave that is no date is logged and counted, and the time of reading shown
            let hm = format_in(began, &local_zone(), "%H:%M").unwrap_or_else(|e| {
                crate::core::fallback::used("vpn start time", format!("since={began}: {e}"), "the time it was read");
                format_in(now, &local_zone(), "%H:%M").expect("the clock is in range")
            });
            let text = format!("VPN sign-in started at {hm}. Approve on your phone only if you asked for it.");
            self.notices.push(Notice { kind: NoticeKind::Started, t: now, text });
            let over = self.notices.len().saturating_sub(KEEP_NOTICES);
            self.notices.drain(..over);
        } else if prev.is_some_and(|p| st.run < p) {
            eprintln!("job serve: vpn: the helper's run number went back to {}; counting from there", st.run);
        }
        self.run = Some(st.run);
        true
    }

    /// A view of the sign-in page was opened by `device` at `now`: told of once, with no frame and no text.
    fn take_view(&mut self, device: std::net::IpAddr, now: f64) {
        let hm = format_in(now, &local_zone(), "%H:%M").expect("the clock is in range");
        self.notices.push(Notice { kind: NoticeKind::View, t: now, text: format!("The VPN sign-in view was opened from {device} at {hm}.") });
        let over = self.notices.len().saturating_sub(KEEP_NOTICES);
        self.notices.drain(..over);
    }

    /// Take in a good reading made at `now`. A session enters the history only when both its start and its end were seen.
    pub fn take(&mut self, seen: Seen, now: f64, rules: Rules) {
        let prev = self.session.take();
        let fresh = prev.as_ref().is_some_and(|p| now - p.seen <= STALE_S);
        let up = matches!(seen, Seen::Up { .. });
        let start = match seen {
            Seen::Up { start } => start,
            Seen::Down => None,
        };
        // the same session goes on: no change of state, and the process (when it tells) is the one seen before
        // fallback: without a start time only a fresh reading continues
        let same = prev.as_ref().filter(|p| p.up == up && start.map_or(fresh, |s| (s - p.since).abs() <= 2.0));
        let (since, exact) = match (same, start) {
            (_, Some(s)) => (s, true),
            (Some(p), None) => (p.since, p.exact),
            // a change between two readings in a row happened within the last minute
            (None, None) => (now, fresh),
        };
        if let Some(p) = prev.as_ref().filter(|p| p.up && same.is_none()) {
            if fresh && p.exact {
                // fallback: no new start means the end is now
                let end = start.map_or(now, |s| s.min(now));
                self.history.push(Finished { start: p.since, end, length_s: end - p.since });
                let over = self.history.len().saturating_sub(KEEP);
                self.history.drain(..over);
            } else {
                eprintln!("job serve: vpn: the session up since {:.0} ended at a time or after a start not seen; not put in the history", p.since);
            }
        }
        let mut warned = same.is_some_and(|p| p.warned);
        if let Some(p) = prev.as_ref().filter(|p| p.up && !up) {
            self.notices.push(Notice { kind: NoticeKind::Drop, t: now, text: dropped(p, now) });
        }
        // a start that was not seen gives no time to the cut
        if let Some(limit) = rules.limit_s.filter(|_| up && exact && !warned) {
            let left = since + limit - now;
            if left > 0.0 && left <= rules.warn_before_s {
                let (ran, all) = (minutes(now - since), minutes(limit));
                let text = format!("The cluster VPN is cut in about {} (up {} of {}).", hm((all - ran).max(1)), hm(ran), hm(all));
                self.notices.push(Notice { kind: NoticeKind::Warn, t: now, text });
                warned = true;
            }
        }
        let over = self.notices.len().saturating_sub(KEEP_NOTICES);
        self.notices.drain(..over);
        self.session = Some(Session { up, since, exact, seen: now, warned });
    }
}

/// Is there a Reconnect button for the status block `vpn` to point to: set up, and its helper found?
pub fn has_button(vpn: &Value) -> bool {
    vpn.get("reconnect").is_some_and(|r| r["missing"].is_null())
}

/// The VPN as the dashboard last saw it, for a process other than it.
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    Up,
    Down,
    /// The reason it is not known.
    Unknown(String),
}

/// Read `vpn.json` of `state_dir` at `now`; a reading older than [`STALE_S`] says nothing.
pub fn link_at(state_dir: &std::path::Path, now: f64) -> Link {
    let file = state_dir.join("vpn.json");
    let record: Record = match std::fs::read(&file) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(r) => r,
            Err(e) => return Link::Unknown(format!("cannot read {}: {e}", file.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Link::Unknown("the dashboard has not read it".into()),
        Err(e) => return Link::Unknown(format!("cannot read {}: {e}", file.display())),
    };
    match record.session {
        Some(s) if now - s.seen <= STALE_S => {
            if s.up {
                Link::Up
            } else {
                Link::Down
            }
        }
        Some(s) => Link::Unknown(format!("no reading for {:.0} s", now - s.seen)),
        None => Link::Unknown("the dashboard has not read it".into()),
    }
}

#[derive(Default)]
struct Held {
    record: Record,
    /// When the last reading was made and why it failed, if it did.
    last: Option<(f64, std::result::Result<(), String>)>,
    /// Why `vpn.json` cannot be used; nothing is written over it.
    broken: Option<String>,
    /// The helper's last good line.
    run_last: Option<RunStatus>,
    /// Why the helper's status could not be read, so that each new reason is logged once.
    run_error: Option<Failure>,
}

pub struct Vpn {
    cfg: VpnConfig,
    rules: Rules,
    windows: SystemScanner,
    file: PathBuf,
    held: Mutex<Held>,
    reconnect: Option<Reconnect>,
    views: Option<Views>,
}

impl Vpn {
    /// None without a `[vpn]` table in the config.
    pub fn new(cfg: &Config) -> Option<Vpn> {
        let vpn = cfg.vpn.clone()?;
        let file = cfg.state_dir.join("vpn.json");
        let mut held = Held::default();
        match std::fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(r) => held.record = r,
                Err(e) => held.broken = Some(format!("cannot read {}: {e}", file.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => held.broken = Some(format!("cannot read {}: {e}", file.display())),
        }
        if let Some(e) = &held.broken {
            eprintln!("job serve: vpn: {e}");
        }
        let rules = Rules { limit_s: vpn.limit_s, warn_before_s: cfg.vpn_warn_before.as_secs_f64() };
        let reconnect = vpn.reconnect.clone().map(Reconnect::new);
        let views = vpn.view.clone().map(|v| Views::new(v, &cfg.state_dir));
        Some(Vpn { rules, cfg: vpn, windows: SystemScanner::new(cfg), file, held: Mutex::new(held), reconnect, views })
    }

    /// The live view of the sign-in page, when set up.
    pub fn views(&self) -> Option<&Views> {
        self.views.as_ref()
    }

    fn save(&self, record: &Record) {
        let saved = serde_json::to_vec(record).map_err(|e| Error::Other(e.to_string())).and_then(|b| write_atomic(&self.file, &b, Mode::Default));
        if let Err(e) = saved {
            eprintln!("job serve: vpn: the history is not saved: {e}");
        }
    }

    /// Keep a line the helper gave.
    fn keep_run(&self, st: &RunStatus, now: f64) {
        let mut h = self.held.lock().expect("vpn lock");
        h.run_last = Some(st.clone());
        h.run_error = None;
        if h.broken.is_none() && h.record.take_run(st, now) {
            self.save(&h.record);
        }
    }

    /// `vpn start`; none without `reconnect_cmd`. Only for a tap.
    pub fn reconnect_start(&self, now: f64) -> Option<std::result::Result<RunStatus, Failure>> {
        let answer = self.reconnect.as_ref()?.start();
        // fallback: a failed start has no line to keep; the answer carries its cause
        if let Ok(st) = &answer {
            self.keep_run(st, now);
        }
        Some(answer)
    }

    /// `vpn status`, at most 2 s old; none without `reconnect_cmd`.
    pub fn reconnect_status(&self, now: f64) -> Option<std::result::Result<RunStatus, Failure>> {
        let (answer, fresh) = self.reconnect.as_ref()?.status();
        // fallback: a failed or cached answer has no new line to keep; the answer carries its cause
        if let Some(st) = answer.as_ref().ok().filter(|_| fresh) {
            self.keep_run(st, now);
        }
        Some(answer)
    }

    /// `vpn status` run now; none without `reconnect_cmd`.
    pub fn reconnect_status_now(&self, now: f64) -> Option<std::result::Result<RunStatus, Failure>> {
        let answer = self.reconnect.as_ref()?.status_now();
        // fallback: a failed answer has no new line to keep; the answer carries its cause
        if let Ok(st) = &answer {
            self.keep_run(st, now);
        }
        Some(answer)
    }

    /// Keep the notice that a view was opened, for the phone's alert; an error when the history cannot hold it.
    pub fn viewed(&self, device: std::net::IpAddr, now: f64) -> std::result::Result<(), String> {
        let mut h = self.held.lock().expect("vpn lock");
        if let Some(why) = &h.broken {
            return Err(why.clone());
        }
        h.record.take_view(device, now);
        self.save(&h.record);
        Ok(())
    }

    /// The minute's look at the helper, so that a run is told of with no page open.
    pub fn watch_reconnect(&self, now: f64) {
        let Some(Err(e)) = self.reconnect_status(now) else { return };
        if matches!(e, Failure::Missing(_)) {
            return; // logged once, where it is found
        }
        let mut h = self.held.lock().expect("vpn lock");
        if h.run_error.as_ref() != Some(&e) {
            eprintln!("job serve: vpn reconnect status: {e}");
            h.run_error = Some(e);
        }
    }

    fn read(&self) -> Result<Seen> {
        let py = self.windows.python()?;
        let text = |x: &Option<String>| x.clone().unwrap_or_default(); // fallback: the script reads an empty argument as "not asked"
        let o = proc::run(Command::new(crate::core::testrun::program(&py).map_err(Error::Other)?).args(["-I", "-c", SCRIPT]).arg(text(&self.cfg.process)).arg(text(&self.cfg.interface)), Some(LIMIT))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("the Windows reading failed: {}", o.stderr.trim().lines().last().unwrap_or("no message")))); // fallback: only the wording of the error
        }
        let probe: Probe = serde_json::from_str(o.stdout.trim()).map_err(|e| Error::Other(format!("the Windows reading is not the expected JSON ({e}): {:?}", o.stdout.trim())))?;
        judge(&self.cfg, &probe).map_err(Error::Other)
    }

    /// Look at Windows once and keep what it says. Takes as long as Windows does: never call it while serving a request.
    pub fn tick(&self, now: f64) {
        let got = self.read();
        let mut h = self.held.lock().expect("vpn lock");
        if h.broken.is_some() {
            return;
        }
        match got {
            Ok(seen) => {
                h.record.take(seen, now, self.rules);
                h.last = Some((now, Ok(())));
                self.save(&h.record);
            }
            Err(e) => {
                let why = e.to_string();
                if !matches!(&h.last, Some((_, Err(old))) if *old == why) {
                    eprintln!("job serve: vpn unknown: {why}");
                }
                h.last = Some((now, Err(why)));
            }
        }
    }

    /// The status key `vpn`.
    pub fn status(&self, now: f64) -> Value {
        let h = self.held.lock().expect("vpn lock");
        let length = |f: &Finished| f.length_s.round();
        let longest = h.record.history.iter().map(length).max_by(f64::total_cmp);
        let last = h.record.history.last().map(length);
        // when the last reading was made, once that is too old: for `web::status`, which words the age for the client that asks
        let mut read_t = None;
        let why = match (&h.broken, &h.last) {
            (Some(e), _) => Some(e.clone()),
            (None, None) => Some("not read yet".into()),
            (None, Some((_, Err(e)))) => Some(e.clone()),
            (None, Some((at, Ok(())))) if now - at > STALE_S => {
                read_t = Some(*at);
                Some(format!("no reading for {:.0} s", now - at))
            }
            // fallback: a fresh good reading has no reason
            _ => None,
        };
        let s = h.record.session.as_ref().filter(|_| why.is_none());
        let mut v = json!({
            // fallback: no usable session is reported as unknown
            "state": s.map_or("unknown", |s| if s.up { "up" } else { "down" }),
            "since": s.map(|s| s.since),
            "exact": s.map(|s| s.exact),
            "up_s": s.filter(|s| s.up).map(|s| (now - s.since).max(0.0).round()),
            "limit_s": self.cfg.limit_s,
            "longest_s": longest,
            "last_s": last,
        });
        if let Some(why) = why {
            v["reason"] = json!(why);
        }
        if let Some(t) = read_t {
            v["read_t"] = json!(t);
        }
        if let Some(url) = &self.cfg.signin_url {
            v["signin_url"] = json!(url.as_str());
        }
        if let Some(r) = &self.reconnect {
            // due: down, or the limit is within `vpn_warn_before`; an unknown state is not
            let due = s.is_some_and(|s| !s.up || self.cfg.limit_s.is_some_and(|l| s.since + l - now <= self.rules.warn_before_s));
            v["reconnect"] = json!({"due": due, "last": h.run_last, "missing": r.missing()});
            if let Some(w) = &self.views {
                v["reconnect"]["view"] = json!({"missing": w.missing()});
            }
        }
        if !h.record.notices.is_empty() {
            v["notices"] = json!(h.record.notices);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(process: bool, interface: bool) -> VpnConfig {
        VpnConfig { process: process.then(|| "tunnel".into()), interface: interface.then(|| "*vpn*".into()), limit_s: None, signin_url: None, reconnect: None, view: None }
    }

    const NO_LIMIT: Rules = Rules { limit_s: None, warn_before_s: 1800.0 };
    /// A 10 h limit, told of 30 min before.
    const TEN_H: Rules = Rules { limit_s: Some(36000.0), warn_before_s: 1800.0 };

    fn texts(r: &Record) -> Vec<(NoticeKind, &str)> {
        r.notices.iter().map(|n| (n.kind, n.text.as_str())).collect()
    }

    #[test]
    fn the_warning_comes_at_the_threshold_once_per_connection() {
        let mut r = Record::default();
        let up = Seen::Up { start: Some(1000.0) };
        r.take(up, 1000.0 + 34140.0, TEN_H); // 31 min left
        assert_eq!(texts(&r), []);
        r.take(up, 1000.0 + 34200.0, TEN_H); // 30 min left
        r.take(up, 1000.0 + 34260.0, TEN_H);
        let first = (NoticeKind::Warn, "The cluster VPN is cut in about 30 min (up 9 h 30 of 10 h).");
        assert_eq!(texts(&r), [first]);
        // a new connection is warned of anew
        let again = Seen::Up { start: Some(50000.0) };
        r.take(again, 50000.0 + 35700.0, TEN_H);
        assert_eq!(texts(&r), [first, (NoticeKind::Warn, "The cluster VPN is cut in about 5 min (up 9 h 55 of 10 h).")]);
    }

    #[test]
    fn no_warning_without_a_limit_or_a_seen_start() {
        let mut r = Record::default();
        r.take(Seen::Up { start: Some(1000.0) }, 1000.0 + 35000.0, NO_LIMIT);
        let mut s = Record::default();
        s.take(Seen::Up { start: None }, 1000.0, Rules { limit_s: Some(60.0), warn_before_s: 1800.0 });
        assert_eq!((texts(&r), texts(&s)), (vec![], vec![]));
    }

    #[test]
    fn a_drop_is_one_line_and_an_unseen_one_says_so() {
        let clock = |t: i64| jiff::Timestamp::from_second(t).unwrap().to_zoned(jiff::tz::TimeZone::system()).strftime("%H:%M").to_string();
        let mut r = Record::default();
        r.take(Seen::Down, 900.0, TEN_H);
        assert_eq!(texts(&r), [], "down at a start, never seen up");
        r.take(Seen::Up { start: Some(1000.0) }, 1000.0, NO_LIMIT);
        r.take(Seen::Up { start: Some(1000.0) }, 36700.0, NO_LIMIT);
        r.take(Seen::Down, 36760.0, NO_LIMIT); // 35760 s = 596 min
        r.take(Seen::Down, 36820.0, NO_LIMIT);
        assert_eq!(texts(&r), [(NoticeKind::Drop, format!("The cluster VPN dropped at {} after 9 h 56.", clock(36760)).as_str())]);
        r.take(Seen::Up { start: Some(40000.0) }, 40000.0, NO_LIMIT);
        r.take(Seen::Down, 50000.0, NO_LIMIT);
        assert_eq!(r.notices[1].text, format!("The cluster VPN is down; it was last seen up at {}.", clock(40000)));
    }

    #[test]
    fn a_reading_is_judged_by_what_the_config_asks() {
        let p = |process_start, interface_up| Probe { process_start, interface_up };
        assert_eq!(judge(&cfg(true, false), &p(Some(5.0), None)), Ok(Seen::Up { start: Some(5.0) }));
        assert_eq!(judge(&cfg(true, false), &p(None, None)), Ok(Seen::Down));
        assert_eq!(judge(&cfg(false, true), &p(None, Some(true))), Ok(Seen::Up { start: None }));
        assert_eq!(judge(&cfg(true, true), &p(Some(5.0), Some(false))), Ok(Seen::Down), "still connecting is not up");
        assert!(judge(&cfg(true, true), &p(None, Some(true))).unwrap_err().contains("tunnel"));
        assert!(judge(&cfg(false, true), &p(None, None)).is_err(), "no answer about the interface is never down or up");
    }

    #[test]
    fn a_down_up_change_is_kept_as_one_finished_session() {
        let mut r = Record::default();
        r.take(Seen::Up { start: Some(100.0) }, 1000.0, NO_LIMIT);
        r.take(Seen::Up { start: Some(100.0) }, 1060.0, NO_LIMIT);
        r.take(Seen::Down, 1120.0, NO_LIMIT); // up from 100 to 1120: 1020 s
        let down = r.session.clone().unwrap();
        assert_eq!((down.up, down.since, down.exact), (false, 1120.0, true));
        r.take(Seen::Down, 1180.0, NO_LIMIT);
        assert_eq!(r.session.as_ref().unwrap().since, 1120.0);
        r.take(Seen::Up { start: Some(1200.0) }, 1240.0, NO_LIMIT);
        // reconnected between two readings: the old session ends where the new one starts, 50 s long
        r.take(Seen::Up { start: Some(1250.0) }, 1300.0, NO_LIMIT);
        let got: Vec<(f64, f64, f64)> = r.history.iter().map(|f| (f.start, f.end, f.length_s)).collect();
        assert_eq!(got, [(100.0, 1120.0, 1020.0), (1200.0, 1250.0, 50.0)]);
    }

    #[test]
    fn times_the_server_did_not_see_are_not_made_up() {
        let mut r = Record::default();
        // interface only: already up at the first look, so its start is not known
        r.take(Seen::Up { start: None }, 1000.0, NO_LIMIT);
        r.take(Seen::Down, 1060.0, NO_LIMIT);
        assert!(r.history.is_empty(), "no length for a session whose start was not seen");
        r.take(Seen::Up { start: None }, 1120.0, NO_LIMIT);
        assert!(r.session.as_ref().unwrap().exact, "it came up between two readings");
        // the server was off for an hour: the end of that session was not seen
        r.take(Seen::Down, 4720.0, NO_LIMIT);
        assert!(r.history.is_empty());
        assert!(!r.session.as_ref().unwrap().exact);
    }

    #[test]
    fn only_the_last_fifty_sessions_are_kept() {
        let mut r = Record::default();
        for i in 0..60 {
            let t = 1000.0 + 120.0 * i as f64;
            r.take(Seen::Up { start: Some(t) }, t, NO_LIMIT);
            r.take(Seen::Down, t + 60.0, NO_LIMIT);
        }
        assert_eq!((r.history.len(), r.history[0].start), (50, 1000.0 + 120.0 * 10.0));
    }

    #[test]
    fn an_old_or_missing_reading_is_unknown() {
        let vpn = Vpn { views: None, cfg: cfg(true, false), rules: NO_LIMIT, windows: SystemScanner::new(&Config::parse(None, "none", &|k| (k == "HOME").then(|| "/home/u".into())).unwrap()), file: PathBuf::new(), held: Mutex::default(), reconnect: None };
        assert_eq!(vpn.status(0.0)["reason"], json!("not read yet"));
        {
            let mut h = vpn.held.lock().unwrap();
            h.record.take(Seen::Up { start: Some(100.0) }, 1000.0, NO_LIMIT);
            h.last = Some((1000.0, Ok(())));
        }
        assert_eq!(vpn.status(1000.0)["state"], json!("up"));
        let old = vpn.status(1000.0 + STALE_S + 1.0);
        assert_eq!((old["state"].clone(), old["up_s"].clone()), (json!("unknown"), Value::Null));
        // the age in words, and the last reading's time for an answer that words the age itself
        assert_eq!((old["reason"].clone(), old["read_t"].clone()), (json!("no reading for 181 s"), json!(1000.0)));
        assert_eq!(vpn.status(1000.0).get("read_t"), None);
    }
}
