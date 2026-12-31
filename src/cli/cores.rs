//! What `job ls` and `job top` need two readings for (CORES, the processes outside any job, the machine's CPU), taken
//! from the dashboard server's last sample. The figures are the server's own `status::measure`; with no usable answer
//! the command takes its two readings itself.

use super::commands::dashboard_get;
use super::ctx::{Ctx, Res};
use super::status::Unmanaged;
use crate::core::{fallback, Error};
use crate::web::assets::sha1_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The server's route for its last reading.
pub const PATH: &str = "/api/cores";
/// A reading older than this is not used: the server's slow period of 5 s with nobody watching, the 0.6 s its sample takes,
/// and margin (1 of 7 live readings was 6.66 s old).
pub const MAX_AGE: AgeMs = AgeMs(7500);
/// How long after asking a command waits for the answer.
const TIMEOUT: Duration = Duration::from_millis(150);
/// `1`: never ask the server (tests and the comparison harness, which have none of their own).
const SWITCH: &str = "JOB_CORES_LOCAL";

/// CPU in use over a sampling interval, in percent of one core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CorePct(pub i64);

/// The age of a reading in milliseconds, as the server that took it counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgeMs(pub u64);

/// What takes two readings to know about one job.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobRates {
    /// None: the job had no first reading.
    pub cpu_now: Option<CorePct>,
    /// Threads ready to run, the mean of the readings.
    pub runnable: Option<i64>,
    pub oversub: bool,
    /// Bytes per second.
    pub io_read: Option<i64>,
    pub io_write: Option<i64>,
}

/// Everything a status gets from the difference of two readings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rates {
    pub jobs: BTreeMap<String, JobRates>,
    /// Every heavy process outside the jobs, the heaviest first.
    pub unmanaged: Vec<Unmanaged>,
    /// The machine's CPU in use, %.
    pub cpu_busy: f64,
}

#[derive(Serialize, Deserialize)]
struct Reading {
    /// Which state folder's jobs these are (see [`state_id`]).
    state: String,
    age_ms: AgeMs,
    rates: Rates,
}

fn state_id(dir: &Path) -> Res<String> {
    let real = std::fs::canonicalize(dir).map_err(|e| Error::io("canonicalize", dir, e))?;
    Ok(sha1_hex(&[real.as_os_str().as_encoded_bytes()]))
}

/// The body of [`PATH`]: the rates of the sample taken at `taken`, asked for at `now` (seconds since the epoch).
pub fn answer(state_dir: &Path, rates: &Rates, taken: f64, now: f64) -> Res<Value> {
    let age = AgeMs(((now - taken).max(0.0) * 1000.0).round() as u64);
    Ok(json!(Reading { state: state_id(state_dir)?, age_ms: age, rates: rates.clone() }))
}

/// Whether this command may ask the server.
pub fn allowed() -> Res<bool> {
    match std::env::var_os(SWITCH) {
        None => Ok(true),
        Some(v) if v.is_empty() || v == "0" => Ok(true),
        Some(v) if v == "1" => Ok(false),
        Some(v) => Err(Error::Other(format!("{SWITCH} must be 0 or 1, not {v:?}")).into()),
    }
}

/// A question on its way to the server.
pub struct Asked {
    answer: mpsc::Receiver<Result<Option<(String, String)>, String>>,
    at: Instant,
}

/// Ask the server now, on a thread of its own: the caller reads its records meanwhile.
pub fn ask(ctx: &Ctx) -> Asked {
    let (send, answer) = mpsc::channel();
    let (host, port, at) = (ctx.cfg.host.clone(), ctx.cfg.port, Instant::now());
    // not joined: a server that hangs must not hold the command; the thread ends with the process
    std::thread::spawn(move || {
        // fallback: a caller that has stopped waiting no longer wants the answer
        let _ = send.send(dashboard_get(&host, port, PATH, "X-Not-A-Viewer: 1\r\n", Duration::from_secs(1)));
    });
    Asked { answer, at }
}

impl Asked {
    /// The server's rates, if it has some this command may use; waits until [`TIMEOUT`] after the question at most.
    /// None without a word: no server, one of another state folder or an older release, or a reading too old.
    pub fn wait(self, state_dir: &Path) -> Option<Rates> {
        match self.usable(state_dir) {
            Ok(rates) => rates,
            Err(why) => {
                // fallback: the command takes its own two readings, as with no server
                fallback::used("dashboard CPU reading", why, "two readings 0.6 s apart");
                None
            }
        }
    }

    fn usable(self, state_dir: &Path) -> Result<Option<Rates>, String> {
        let got = match self.answer.recv_timeout(TIMEOUT.saturating_sub(self.at.elapsed())) {
            Ok(got) => got?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(format!("no answer within {} ms", TIMEOUT.as_millis())),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the asking thread ended with no answer".into()),
        };
        let Some((status, body)) = got else { return Ok(None) };
        match status.split_whitespace().nth(1) {
            Some("200") => {}
            // 404: a release without the route; 503: no sample yet
            Some("404" | "503") => return Ok(None),
            _ => return Err(format!("the answer was {status:?}, not 200")),
        }
        let r: Reading = serde_json::from_str(&body).map_err(|e| format!("the answer is no reading: {e}"))?;
        if r.state != state_id(state_dir).map_err(|f| super::ctx::describe(&f))? || r.age_ms > MAX_AGE {
            return Ok(None);
        }
        Ok(Some(r.rates))
    }
}
