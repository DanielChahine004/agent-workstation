//! A `--gpu` job's GPU-busy share, and the watch for a holder that leaves the GPU almost unused while another job waits for
//! it. The only reading there is comes from the whole GPU (`utilization.gpu`); the job holds the one GPU lock, so what it
//! reads is at least the job's own use: a share under the threshold is under it for the job too. Nothing is stopped.

use crate::core::record::JobRecord;
use crate::core::units::GpuIdleRule as Rule;
use crate::core::{Error, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;

/// `{"busy_s", "held_s", "unread_s", "busy_pct"}`, kept current while the job runs.
pub const SHARE_KEY: &str = "gpu_share";
/// `{"t", "busy_pct", "over_s", "waiting"}`, set once, when the watch first fires.
pub const IDLE_KEY: &str = "gpu_idle";
/// When the job news told the session.
pub const NOTED_KEY: &str = "gpu_idle_noted";

#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd)]
pub struct BusySeconds(pub f64);

/// Seconds the job held the GPU, split by whether a utilisation reading covers them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HeldSeconds {
    pub read: f64,
    pub unread: f64,
}

/// Seconds sampled busy over seconds held.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Share {
    pub busy: BusySeconds,
    pub held: HeldSeconds,
}

impl Share {
    /// The busy percentage of the seconds that were read; None when none were.
    pub fn busy_pct(&self) -> Option<f64> {
        (self.held.read > 0.0).then(|| 100.0 * self.busy.0 / self.held.read)
    }

    pub fn to_value(&self) -> Value {
        let r1 = |x: f64| (x * 10.0).round() / 10.0;
        json!({"busy_s": r1(self.busy.0), "held_s": r1(self.held.read + self.held.unread), "unread_s": r1(self.held.unread),
               "busy_pct": self.busy_pct().map(r1)})
    }
}

/// The share of a running job, and its readings over the last [`Rule::after`].
#[derive(Debug, Default)]
pub struct Watch {
    pub share: Share,
    /// `(seconds, busy seconds)` of each reading in the window.
    window: VecDeque<(f64, f64)>,
}

impl Watch {
    /// `secs` went by and the GPU read `util` percent; None: it could not be read, which is not idle. Returns the busy
    /// percentage and length of the window when a full window is under the rule's threshold.
    pub fn add(&mut self, rule: Rule, secs: f64, util: Option<f64>) -> Option<(f64, f64)> {
        let Some(util) = util else {
            self.share.held.unread += secs;
            self.window.clear();
            return None;
        };
        let busy = util / 100.0 * secs;
        self.share.held.read += secs;
        self.share.busy.0 += busy;
        self.window.push_back((secs, busy));
        let after = rule.after.as_secs_f64();
        let mut span: f64 = self.window.iter().map(|w| w.0).sum();
        while let Some(&(first, _)) = self.window.front() {
            if span - first < after {
                break;
            }
            span -= first;
            self.window.pop_front();
        }
        let pct = 100.0 * self.window.iter().map(|w| w.1).sum::<f64>() / span;
        (span >= after && pct < f64::from(rule.under.0)).then_some((pct, span))
    }
}

/// The jobs waiting for the GPU besides `holder`, as `name (id, by session)`. A job still waiting for memory is in state
/// `waiting`, not `queued`: it does not wait for the GPU yet.
pub fn waiters(jobs: &[JobRecord], holder: &str) -> Vec<String> {
    jobs.iter()
        .filter(|j| j.id() != holder && j.bool("gpu") == Some(true) && j.state() == "queued")
        .map(|j| {
            // fallback: a job with no name is shown by its ID
            let name = j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id());
            // fallback: a record with no `by` names none
            let by = j.str("by").map(|b| format!(", by {b}")).unwrap_or_default();
            format!("{name} ({}{by})", j.id())
        })
        .collect()
}

/// The value of [`IDLE_KEY`].
pub fn idle_value(now: f64, (pct, over): (f64, f64), waiting: &[String]) -> Value {
    json!({"t": now, "busy_pct": (pct * 10.0).round() / 10.0, "over_s": over.round(), "waiting": waiting})
}

/// The job-news text of a job the watch fired on; None when it has not. A record that does not read back is an error.
pub fn news_reason(rec: &JobRecord) -> Result<Option<String>> {
    let Some(v) = rec.get(IDLE_KEY) else { return Ok(None) };
    let bad = || Error::Record(format!("job {}: bad `{IDLE_KEY}`: {v}", rec.id()));
    let pct = v["busy_pct"].as_f64().ok_or_else(bad)?;
    let over = v["over_s"].as_f64().ok_or_else(bad)?;
    let waiting: Vec<&str> = v["waiting"].as_array().and_then(|a| a.iter().map(Value::as_str).collect()).ok_or_else(bad)?;
    let over = if over >= 60.0 { format!("{:.0} min", over / 60.0) } else { format!("{over:.0} s") };
    Ok(Some(format!("GPU-busy share {pct}% over {over} while {} waited for the GPU; nothing was stopped", waiting.join(" and "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::units::Percent;
    use std::time::Duration;

    const RULE: Rule = Rule { after: Duration::from_secs(600), under: Percent(10) };

    #[test]
    fn the_window_is_the_last_ten_minutes_by_time() {
        let mut w = Watch::default();
        // 5 min fully busy, then idle: the last 10 min hold under 10 % busy only once under 1 min of the busy part is left
        for _ in 0..5 {
            assert_eq!(w.add(RULE, 60.0, Some(100.0)), None);
        }
        for _ in 0..9 {
            assert_eq!(w.add(RULE, 60.0, Some(0.0)), None, "1 busy minute of 10 is 10 %, not under it");
        }
        assert_eq!(w.add(RULE, 60.0, Some(0.0)), Some((0.0, 600.0)));
        // the job's whole share: 5 busy minutes of 15
        assert_eq!(w.share.busy_pct(), Some(100.0 * 300.0 / 900.0));
    }

    #[test]
    fn an_unread_stretch_is_not_idle() {
        let mut w = Watch::default();
        for _ in 0..9 {
            assert_eq!(w.add(RULE, 60.0, Some(0.0)), None);
        }
        assert_eq!(w.add(RULE, 60.0, None), None);
        assert_eq!(w.add(RULE, 60.0, Some(0.0)), None, "the window starts again");
        assert_eq!((w.share.held.read, w.share.held.unread), (600.0, 60.0));
    }
}
