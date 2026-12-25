//! A "waiting on you" item put aside by the user until a date or an event: the `aside` object on the item's own record (a tree
//! step, `core/tree.rs`, or a line of `plan/waiting.jsonl`, `core/waititem.rs`). While away it holds `until` (a date, local
//! midnight) or `when` (the event's words) with `watch` (who is looking for it); once back it holds only `at` and `back` (why).
//! A date needs no write to fire: every reader asks [`Aside::back_reason`] with today's date.

use super::when;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

pub const WHEN_MAX: usize = 120;
const BACK_MAX: usize = 60;

/// A calendar day, written `YYYY-MM-DD`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AsideDate(Date);

impl TryFrom<String> for AsideDate {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let bad = || format!("\"{s}\" is not a date YYYY-MM-DD");
        if s.len() != 10 {
            return Err(bad());
        }
        s.parse::<Date>().map(AsideDate).map_err(|_| bad())
    }
}

impl From<AsideDate> for String {
    fn from(d: AsideDate) -> String {
        d.0.to_string()
    }
}

impl AsideDate {
    /// The local day of unix time `now`.
    pub fn on(now: f64, tz: &TimeZone) -> Result<AsideDate, String> {
        let text = when::format_in(now, tz, "%Y-%m-%d").map_err(|e| e.to_string())?;
        AsideDate::try_from(text)
    }

    /// The day as a row says it: "1 Feb".
    pub fn label(self) -> String {
        self.0.strftime("%-d %b").to_string()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Watch {
    User,
    Session,
}

impl Watch {
    pub fn parse(s: &str) -> Result<Watch, String> {
        match s {
            "user" => Ok(Watch::User),
            "session" => Ok(Watch::Session),
            _ => Err(format!("watch must be user or session, not \"{s}\"")),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aside {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<AsideDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Watch>,
    /// When it was put aside, an ISO time.
    pub at: String,
    /// Why it came back; None while it is away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back: Option<String>,
}

/// What brings an item back.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Condition {
    Until(AsideDate),
    When(String),
}

impl Condition {
    /// Exactly one of the two.
    pub fn from_parts(until: Option<&str>, event: Option<&str>) -> Result<Condition, String> {
        match (until, event) {
            (Some(d), None) => Ok(Condition::Until(AsideDate::try_from(d.to_string())?)),
            (None, Some(w)) => Ok(Condition::When(w.trim().to_string())),
            _ => Err("give one of a date (until) or an event (when)".into()),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Change {
    Put(Condition, Option<Watch>),
    /// The session says it can see the event, or no longer can.
    Watch(Watch),
    Back(String),
}

fn one_line(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}

impl Aside {
    pub fn check(&self) -> Result<(), String> {
        if super::when::parse_since(&self.at, 0.0, &TimeZone::UTC).is_err() {
            return Err("aside \"at\" must be an ISO time".into());
        }
        if let Some(b) = &self.back {
            if self.until.is_some() || self.when.is_some() || self.watch.is_some() {
                return Err("an aside that is back holds only \"at\" and \"back\"".into());
            }
            return one_line(b, BACK_MAX).then_some(()).ok_or_else(|| format!("aside \"back\" must be 1 to {BACK_MAX} characters"));
        }
        match (&self.until, &self.when, self.watch) {
            (Some(_), None, None) => Ok(()),
            (None, Some(w), Some(_)) if one_line(w, WHEN_MAX) => Ok(()),
            (None, Some(_), Some(_)) => Err(format!("aside \"when\" must be 1 to {WHEN_MAX} characters on one line")),
            _ => Err("aside needs \"until\", or \"when\" with \"watch\"".into()),
        }
    }

    /// Why the item is back on `today`; None while it is away. A date that has come needs no write.
    pub fn back_reason(&self, today: AsideDate) -> Option<String> {
        self.back.clone().or_else(|| self.until.filter(|d| *d <= today).map(AsideDate::label))
    }

    /// Write the `back` marker of a date that has come; true when this changed something.
    pub fn settle(&mut self, today: AsideDate) -> bool {
        if self.back.is_some() {
            return false;
        }
        let Some(why) = self.back_reason(today) else { return false };
        self.until = None;
        self.back = Some(why);
        true
    }
}

/// The record after `change` to `old`, on the day `today`, `at` being the time of a put-aside.
pub fn apply(old: Option<&Aside>, change: Change, today: AsideDate, at: &str) -> Result<Aside, String> {
    let away = old.filter(|a| a.back_reason(today).is_none());
    let new = match change {
        Change::Put(Condition::Until(d), watch) => {
            if d <= today {
                return Err(format!("{} is not after today", String::from(d)));
            }
            if watch.is_some() {
                return Err("watch is for an event, not a date".into());
            }
            Aside { until: Some(d), when: None, watch: None, at: at.into(), back: None }
        }
        Change::Put(Condition::When(w), watch) => Aside { until: None, when: Some(w), watch: Some(watch.unwrap_or(Watch::User)), at: at.into(), back: None }, // fallback: the user watches until a session says it can
        Change::Watch(w) => {
            let a = away.filter(|a| a.when.is_some()).ok_or("this item is not put aside until an event")?;
            Aside { watch: Some(w), ..a.clone() }
        }
        Change::Back(why) => {
            let a = away.ok_or("this item is not put aside")?;
            Aside { until: None, when: None, watch: None, at: a.at.clone(), back: Some(why) }
        }
    };
    new.check()?;
    Ok(new)
}

/// The record a JSON object holds; `Err` names what is wrong.
pub fn from_value(v: &serde_json::Value) -> Result<Aside, String> {
    let a: Aside = serde_json::from_value(v.clone()).map_err(|e| format!("\"aside\": {e}"))?;
    a.check()?;
    Ok(a)
}

/// The local day and the ISO time of unix time `now`.
pub fn clock(now: f64) -> Result<(AsideDate, String), String> {
    let tz = when::local_zone();
    Ok((AsideDate::on(now, &tz)?, when::format_in(now, &tz, "%Y-%m-%dT%H:%M:%S%:z").map_err(|e| e.to_string())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(s: &str) -> AsideDate {
        AsideDate::try_from(s.to_string()).unwrap()
    }

    const AT: &str = "2026-12-26T09:00:00+11:00";

    #[test]
    fn a_date_item_is_away_before_its_date_and_back_from_it() {
        let a = apply(None, Change::Put(Condition::Until(day("2027-02-01")), None), day("2026-12-26"), AT).unwrap();
        assert_eq!(a.back_reason(day("2027-01-31")), None);
        assert_eq!(a.back_reason(day("2027-02-01")), Some("1 Feb".into()));
        let mut b = a.clone();
        assert!(!b.settle(day("2027-01-31")));
        assert!(b.settle(day("2027-02-02")));
        assert_eq!(serde_json::to_value(&b).unwrap(), serde_json::json!({"at": AT, "back": "1 Feb"}));
    }

    #[test]
    fn local_midnight_starts_the_day() {
        // 2027-02-01 00:00 in Sydney (UTC+11) is 2027-01-31 13:00 UTC = 1801400400
        let tz = TimeZone::get("Australia/Sydney").unwrap();
        assert_eq!(AsideDate::on(1_801_400_399.0, &tz).unwrap(), day("2027-01-31"));
        assert_eq!(AsideDate::on(1_801_400_400.0, &tz).unwrap(), day("2027-02-01"));
    }

    #[test]
    fn an_event_item_comes_back_by_each_reason_and_only_once() {
        let today = day("2026-12-26");
        let a = apply(None, Change::Put(Condition::When("the reply arrives".into()), None), today, AT).unwrap();
        assert_eq!(a.watch, Some(Watch::User));
        assert_eq!(apply(Some(&a), Change::Watch(Watch::Session), today, AT).unwrap().watch, Some(Watch::Session));
        for why in ["reported by the session", "you said it happened", "brought back"] {
            let b = apply(Some(&a), Change::Back(why.into()), today, AT).unwrap();
            assert_eq!(b.back_reason(today), Some(why.into()));
            assert!(apply(Some(&b), Change::Back(why.into()), today, AT).is_err(), "it is not aside any more");
        }
    }

    #[test]
    fn bad_records_are_refused() {
        let today = day("2026-12-26");
        let long = "x".repeat(WHEN_MAX + 1);
        for c in [Change::Put(Condition::Until(today), None), Change::Put(Condition::When(long), None), Change::Put(Condition::When("  ".into()), None), Change::Put(Condition::Until(day("2027-01-01")), Some(Watch::Session)), Change::Back("brought back".into()), Change::Watch(Watch::Session)] {
            assert!(apply(None, c.clone(), today, AT).is_err(), "{c:?}");
        }
        for bad in [serde_json::json!({"at": AT}), serde_json::json!({"at": AT, "until": "2027-02-30"}), serde_json::json!({"at": AT, "until": "2027-02-01T09:00"}), serde_json::json!({"at": AT, "when": "x"}), serde_json::json!({"at": "soon", "until": "2027-02-01"}), serde_json::json!({"at": AT, "back": "brought back", "when": "x"}), serde_json::json!({"at": AT, "until": "2027-02-01", "extra": 1})] {
            assert!(from_value(&bad).is_err(), "{bad}");
        }
        assert!(from_value(&serde_json::json!({"at": AT, "when": "x", "watch": "user"})).is_ok());
    }
}
