//! How long the VPN has been up (config `[vpn]`, status key `vpn`), for renewing it in time.
//!
//! Flow: a thread of `job serve` asks the Windows Python (the one the drive scans use) once a minute for the start time of the
//! tunnel program and/or whether its interface is connected (`assets/vpnprobe.py`, read only), and keeps the current session and
//! the last 50 finished ones in `<state>/vpn.json`. A status request only reads what the thread last saw. A reading that failed or
//! grew old is `unknown` with its reason, never "up".

use super::machine::SystemScanner;
use crate::core::config::{Config, VpnConfig};
use crate::core::state::{write_atomic, Mode};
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
}

impl Record {
    /// Take in a good reading made at `now`. A session enters the history only when both its start and its end were seen.
    pub fn take(&mut self, seen: Seen, now: f64) {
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
        self.session = Some(Session { up, since, exact, seen: now });
    }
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
}

pub struct Vpn {
    cfg: VpnConfig,
    windows: SystemScanner,
    file: PathBuf,
    held: Mutex<Held>,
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
        Some(Vpn { cfg: vpn, windows: SystemScanner::new(cfg), file, held: Mutex::new(held) })
    }

    fn read(&self) -> Result<Seen> {
        let py = self.windows.python()?;
        let text = |x: &Option<String>| x.clone().unwrap_or_default(); // fallback: the script reads an empty argument as "not asked"
        let o = proc::run(Command::new(&py).args(["-I", "-c", SCRIPT]).arg(text(&self.cfg.process)).arg(text(&self.cfg.interface)), Some(LIMIT))?;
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
                h.record.take(seen, now);
                h.last = Some((now, Ok(())));
                let saved = serde_json::to_vec(&h.record).map_err(|e| Error::Other(e.to_string())).and_then(|b| write_atomic(&self.file, &b, Mode::Default));
                if let Err(e) = saved {
                    eprintln!("job serve: vpn: the history is not saved: {e}");
                }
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
        let why = match (&h.broken, &h.last) {
            (Some(e), _) => Some(e.clone()),
            (None, None) => Some("not read yet".into()),
            (None, Some((_, Err(e)))) => Some(e.clone()),
            (None, Some((at, Ok(())))) if now - at > STALE_S => Some(format!("no reading for {:.0} s", now - at)),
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
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(process: bool, interface: bool) -> VpnConfig {
        VpnConfig { process: process.then(|| "tunnel".into()), interface: interface.then(|| "*vpn*".into()), limit_s: None }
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
        r.take(Seen::Up { start: Some(100.0) }, 1000.0);
        r.take(Seen::Up { start: Some(100.0) }, 1060.0);
        r.take(Seen::Down, 1120.0); // up from 100 to 1120: 1020 s
        let down = r.session.clone().unwrap();
        assert_eq!((down.up, down.since, down.exact), (false, 1120.0, true));
        r.take(Seen::Down, 1180.0);
        assert_eq!(r.session.as_ref().unwrap().since, 1120.0);
        r.take(Seen::Up { start: Some(1200.0) }, 1240.0);
        // reconnected between two readings: the old session ends where the new one starts, 50 s long
        r.take(Seen::Up { start: Some(1250.0) }, 1300.0);
        let got: Vec<(f64, f64, f64)> = r.history.iter().map(|f| (f.start, f.end, f.length_s)).collect();
        assert_eq!(got, [(100.0, 1120.0, 1020.0), (1200.0, 1250.0, 50.0)]);
    }

    #[test]
    fn times_the_server_did_not_see_are_not_made_up() {
        let mut r = Record::default();
        // interface only: already up at the first look, so its start is not known
        r.take(Seen::Up { start: None }, 1000.0);
        r.take(Seen::Down, 1060.0);
        assert!(r.history.is_empty(), "no length for a session whose start was not seen");
        r.take(Seen::Up { start: None }, 1120.0);
        assert!(r.session.as_ref().unwrap().exact, "it came up between two readings");
        // the server was off for an hour: the end of that session was not seen
        r.take(Seen::Down, 4720.0);
        assert!(r.history.is_empty());
        assert!(!r.session.as_ref().unwrap().exact);
    }

    #[test]
    fn only_the_last_fifty_sessions_are_kept() {
        let mut r = Record::default();
        for i in 0..60 {
            let t = 1000.0 + 120.0 * i as f64;
            r.take(Seen::Up { start: Some(t) }, t);
            r.take(Seen::Down, t + 60.0);
        }
        assert_eq!((r.history.len(), r.history[0].start), (50, 1000.0 + 120.0 * 10.0));
    }

    #[test]
    fn an_old_or_missing_reading_is_unknown() {
        let vpn = Vpn { cfg: cfg(true, false), windows: SystemScanner::new(&Config::parse(None, "none", &|k| (k == "HOME").then(|| "/home/u".into())).unwrap()), file: PathBuf::new(), held: Mutex::default() };
        assert_eq!(vpn.status(0.0)["reason"], json!("not read yet"));
        {
            let mut h = vpn.held.lock().unwrap();
            h.record.take(Seen::Up { start: Some(100.0) }, 1000.0);
            h.last = Some((1000.0, Ok(())));
        }
        assert_eq!(vpn.status(1000.0)["state"], json!("up"));
        let old = vpn.status(1000.0 + STALE_S + 1.0);
        assert_eq!((old["state"].clone(), old["up_s"].clone()), (json!("unknown"), Value::Null));
    }
}
