//! The job record: a JSON object whose unknown keys, null values and number kinds survive a read-modify-write.
//!
//! Python writes `null` for a key (`"eta": null`) and omits others; a reader may tell the two apart (`"k" in rec`). So the
//! record keeps the whole object and offers typed accessors, instead of a struct that would drop or default keys.

use super::{Error, Result};
use serde::Serialize;
use serde_json::{ser::PrettyFormatter, Map, Value};

/// Where a live job stands. `web/index.html`'s `JOB_LANES` is this, for the page; a test holds the two equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Its command runs, here or on a machine (a `link-lost` run goes on there).
    Running,
    Paused,
    /// Started, waiting to run.
    Queued,
}

/// The lane of a record's state word; None for a job that is not live, and for a word this build does not know.
pub fn lane_of(word: &str) -> Option<Lane> {
    JobState::parse(word).and_then(JobState::lane)
}

/// Every state a job record can hold: the one list of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Held,
    Starting,
    Waiting,
    Queued,
    Running,
    /// An `--on` run whose ssh link dropped: it may go on at the machine, and the runner follows it again (`run::linklost`).
    LinkLost,
    Paused,
    Done,
    /// The command ran as a check and said no.
    CheckNo,
    /// The check could not run: its setup is broken (`SETUP_BROKEN_EXIT`, or a program missing or not runnable).
    BadSetup,
    /// A fault: crash, out of memory, timeout, a plain command's error, or the job tool's own.
    Failed,
    Stopped,
    Lost,
    Skipped,
    Cancelled,
}

impl JobState {
    pub const ALL: [JobState; 15] = [
        JobState::Held, JobState::Starting, JobState::Waiting, JobState::Queued, JobState::Running, JobState::LinkLost, JobState::Paused, JobState::Done,
        JobState::CheckNo, JobState::BadSetup, JobState::Failed, JobState::Stopped, JobState::Lost, JobState::Skipped, JobState::Cancelled,
    ];

    /// The word a record holds.
    pub const fn as_str(self) -> &'static str {
        match self {
            JobState::Held => "held",
            JobState::Starting => "starting",
            JobState::Waiting => "waiting",
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::LinkLost => "link-lost",
            JobState::Paused => "paused",
            JobState::Done => "done",
            JobState::CheckNo => "check-no",
            JobState::BadSetup => "badsetup",
            JobState::Failed => "failed",
            JobState::Stopped => "stopped",
            JobState::Lost => "lost",
            JobState::Skipped => "skipped",
            JobState::Cancelled => "cancelled",
        }
    }

    pub fn parse(word: &str) -> Option<JobState> {
        JobState::ALL.into_iter().find(|s| s.as_str() == word)
    }

    /// No wildcard arm: a new state does not compile until it chooses.
    pub const fn lane(self) -> Option<Lane> {
        match self {
            JobState::Running | JobState::LinkLost => Some(Lane::Running),
            JobState::Paused => Some(Lane::Paused),
            JobState::Starting | JobState::Waiting | JobState::Queued => Some(Lane::Queued),
            JobState::Held | JobState::Done | JobState::CheckNo | JobState::BadSetup | JobState::Failed | JobState::Stopped | JobState::Lost | JobState::Skipped | JobState::Cancelled => None,
        }
    }

    /// True when a job in this state will not run again. No wildcard arm: a new state does not compile until it chooses.
    pub const fn has_ended(self) -> bool {
        match self {
            JobState::Held | JobState::Starting | JobState::Waiting | JobState::Queued | JobState::Running | JobState::LinkLost | JobState::Paused => false,
            JobState::Done | JobState::CheckNo | JobState::BadSetup | JobState::Failed | JobState::Stopped | JobState::Lost | JobState::Skipped | JobState::Cancelled => true,
        }
    }

    /// The command ran to an end that was not success: a fault, a check's no, or a broken setup. All three stop a chain.
    pub fn ended_nonzero(word: &str) -> bool {
        matches!(JobState::parse(word), Some(JobState::Failed | JobState::CheckNo | JobState::BadSetup))
    }
}

/// The record key of `job run --check --expect-fail`: the check is meant to say no (a test shown failing on old code).
pub const EXPECT_FAIL_KEY: &str = "expect_fail";
/// The record key of a job that ended `done` because its check said no, as it was meant to.
pub const EXPECTED_NO_KEY: &str = "expected_no";

/// The exit code by which a `--check` command says "my setup is broken" (`EX_CONFIG` of sysexits.h).
pub const SETUP_BROKEN_EXIT: i64 = 78;
/// The variable that gives a job that code.
pub const SETUP_BROKEN_ENV: &str = "JOB_SETUP_BROKEN_EXIT";
/// The variable that tells a command its run is a `--score` run (`1`); unset for any other.
pub const SCORE_ENV: &str = "JOB_SCORE";
/// The exit code by which the job tool's own lines report its own fault (a refusal or a lost run on an `--on` machine):
/// `failed`, never a check's answer. 125 is the wrapper's own code by the convention of `timeout` and `env`.
pub const JOB_FAULT_EXIT: i64 = 125;

/// States a job counts as live in (`job.py` LIVE).
pub const LIVE: [&str; 6] = [
    JobState::Starting.as_str(), JobState::Waiting.as_str(), JobState::Queued.as_str(), JobState::Running.as_str(), JobState::Paused.as_str(),
    JobState::LinkLost.as_str(),
];
/// States of an ended job.
pub const ENDED: [&str; 8] = [
    JobState::Done.as_str(), JobState::CheckNo.as_str(), JobState::BadSetup.as_str(), JobState::Failed.as_str(),
    JobState::Stopped.as_str(), JobState::Lost.as_str(), JobState::Skipped.as_str(), JobState::Cancelled.as_str(),
];

/// True for `MMDD-HHMMSS-xxxx` (4 digits, 6 digits, 4 lower-case hex).
pub fn is_job_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 16
        && b[4] == b'-'
        && b[11] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..11].iter().all(u8::is_ascii_digit)
        && b[12..].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobRecord(Map<String, Value>);

impl JobRecord {
    /// A record from a parsed JSON value. It must be an object with string `id` and `state`.
    pub fn from_value(v: Value) -> Result<Self> {
        let Value::Object(m) = v else {
            return Err(Error::Record("job record is not a JSON object".into()));
        };
        for key in ["id", "state"] {
            if !m.get(key).is_some_and(Value::is_string) {
                return Err(Error::Record(format!("job record has no string `{key}`")));
            }
        }
        Ok(JobRecord(m))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(&super::pyjson::encode_nonfinite(text)).map_err(|e| Error::Record(format!("job record is not JSON: {e}")))?;
        Self::from_value(v)
    }

    /// The record as Python writes it: `json.dumps(rec, indent=1)`, no trailing newline.
    pub fn to_text(&self) -> String {
        let mut out = Vec::new();
        let fmt = PrettyFormatter::with_indent(b" ");
        let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
        self.0.serialize(&mut ser).expect("a JSON map always serialises");
        let text = String::from_utf8(out).expect("serde_json writes UTF-8");
        super::pyjson::ascii_escape(&super::pyjson::decode_nonfinite(&text))
    }

    pub fn id(&self) -> &str {
        self.str("id").expect("checked in from_value")
    }

    pub fn state(&self) -> &str {
        self.str("state").expect("checked in from_value")
    }

    /// `submitted`, 0 when absent or not a number (Python sorts on `rec.get("submitted", 0)`).
    pub fn submitted(&self) -> f64 {
        // fallback: a record with no submit time counts as 0, as Python
        self.f64("submitted").unwrap_or(0.0)
    }

    /// `has_ended` as `job ls --json` and the status data show it: null for a state word this build does not know, never a guess.
    pub fn has_ended_value(&self) -> Value {
        // fallback: a state word of another build has no answer and shows as null, which a reader sees is neither true nor false
        JobState::parse(self.state()).map_or(Value::Null, |s| Value::Bool(s.has_ended()))
    }

    /// A `job run --score` run: scored against held-out truth.
    pub fn scoring(&self) -> bool {
        self.bool("score") == Some(true)
    }

    pub fn is_live(&self) -> bool {
        LIVE.contains(&self.state())
    }

    /// The `after` list: absent or null is empty; anything but a list of strings is an error (a job that ran without waiting
    /// for a dependency it was told to wait for would start too early).
    pub fn after(&self) -> Result<Vec<String>> {
        let bad = |what: &str| Error::Record(format!("{}: `after` {what}", self.id()));
        match self.0.get("after") {
            None | Some(Value::Null) => Ok(vec![]),
            Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| bad("holds a value that is not a job id string"))).collect(),
            Some(_) => Err(bad("is not a list")),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// The string at `key`; None when absent, null or not a string.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    pub fn f64(&self, key: &str) -> Option<f64> {
        self.0.get(key).and_then(Value::as_f64)
    }

    pub fn i64(&self, key: &str) -> Option<i64> {
        self.0.get(key).and_then(Value::as_i64)
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        self.0.get(key).and_then(Value::as_bool)
    }

    pub fn set(&mut self, key: &str, v: impl Into<Value>) {
        self.0.insert(key.to_string(), v.into());
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.0.shift_remove(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    /// Python's `_write` rule (job.py:107): "may be stuck" marks a running job only.
    pub(crate) fn before_write(&mut self) {
        if self.state() != "running" {
            self.0.shift_remove("stalled");
            self.0.shift_remove("idle");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
 "id": "1217-110000-ab05",
 "name": "sleep",
 "state": "done",
 "submitted": 1797465600.25,
 "eta": null,
 "threads": 22,
 "ratio": 1.0,
 "after": [],
 "future_key": {"nested": [1, 2.5, null]},
 "note": "café"
}"#;

    #[test]
    fn unknown_keys_nulls_and_number_kinds_survive() {
        let mut r = JobRecord::parse(SAMPLE).unwrap();
        r.set("state", "failed");
        let back = JobRecord::parse(&r.to_text()).unwrap();
        assert_eq!(back.state(), "failed");
        assert!(back.contains("eta") && back.get("eta") == Some(&Value::Null));
        assert_eq!(back.get("threads").unwrap().to_string(), "22"); // int stays int
        assert_eq!(back.get("ratio").unwrap().to_string(), "1.0"); // float stays float
        assert_eq!(back.get("future_key").unwrap().to_string(), r#"{"nested":[1,2.5,null]}"#);
        assert_eq!(back.str("note"), Some("café"));
        let keys: Vec<_> = back.keys().cloned().collect();
        assert_eq!(keys[..3], ["id", "name", "state"]); // order kept
    }

    #[test]
    fn floats_survive_a_read_and_write_to_the_last_digit() {
        // 1797467722.2722425 is a timestamp Rust wrote and Python printed back with `json.dumps`: serde_json without
        // `float_roundtrip` read it as the next double down and wrote ...2423.
        let r = JobRecord::parse(r#"{"id":"a","state":"x","submitted":1797467722.2722425,"t":0.1}"#).unwrap();
        assert!(r.to_text().contains("\"submitted\": 1797467722.2722425,"), "{}", r.to_text());
        assert_eq!(r.f64("submitted"), Some(1797467722.2722425));
    }

    #[test]
    fn text_is_python_indent_1() {
        let r = JobRecord::parse(r#"{"id":"1217-110000-ab05","state":"done","after":["x"],"e":{}}"#).unwrap();
        // json.dumps(rec, indent=1), computed by Python 3 for the same object.
        let expect = "{\n \"id\": \"1217-110000-ab05\",\n \"state\": \"done\",\n \"after\": [\n  \"x\"\n ],\n \"e\": {}\n}";
        assert_eq!(r.to_text(), expect);
    }

    #[test]
    fn bad_records_are_refused() {
        for s in ["[]", "{}", r#"{"id":"x"}"#, r#"{"id":1,"state":"done"}"#, r#"{"id":"x","state":null}"#, "nope"] {
            assert!(JobRecord::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn non_ascii_is_written_as_python_does() {
        // Python 3: json.dumps({"id": "a", "state": "x", "why": "café 日本"}, indent=1)
        let r = JobRecord::parse("{\"id\":\"a\",\"state\":\"x\",\"why\":\"café 日本\"}").unwrap();
        assert_eq!(r.to_text(), "{\n \"id\": \"a\",\n \"state\": \"x\",\n \"why\": \"caf\\u00e9 \\u65e5\\u672c\"\n}");
        assert_eq!(JobRecord::parse(&r.to_text()).unwrap().str("why"), Some("café 日本")); // and reads back
    }

    #[test]
    fn nan_infinity_and_big_ints_are_read_and_kept_as_python_does() {
        // Python's json.loads reads all of these; a record with them is listed, and survives a rewrite unchanged.
        let text = "{\n \"id\": \"a\",\n \"state\": \"done\",\n \"cpu_sec\": NaN,\n \"x\": [\n  Infinity,\n  -Infinity\n ],\n \"huge\": 1180591620717411303424\n}";
        let r = JobRecord::parse(text).unwrap();
        assert_eq!(r.state(), "done");
        assert_eq!(r.to_text(), text);
    }

    #[test]
    fn after_is_a_list_of_ids_or_an_error() {
        let after = |s: &str| JobRecord::parse(&format!(r#"{{"id":"a","state":"x"{s}}}"#)).unwrap().after();
        assert!(after("").unwrap().is_empty() && after(r#","after":null"#).unwrap().is_empty());
        assert_eq!(after(r#","after":["x","y"]"#).unwrap(), ["x", "y"]);
        for bad in [r#","after":"x""#, r#","after":["x",1]"#, r#","after":{"a":1}"#] {
            assert!(after(bad).unwrap_err().to_string().contains("`after`"), "{bad}");
        }
    }

    #[test]
    fn stalled_only_on_running() {
        let mut r = JobRecord::parse(r#"{"id":"a","state":"paused","stalled":true}"#).unwrap();
        r.before_write();
        assert!(!r.contains("stalled"));
        let mut r = JobRecord::parse(r#"{"id":"a","state":"running","stalled":true}"#).unwrap();
        r.before_write();
        assert!(r.contains("stalled"));
    }

    #[test]
    fn job_id_shape() {
        assert!(is_job_id("1217-110000-ab05"));
        for s in ["1217-110000-AB05", "1217-11000-ab05", "1217-110000-ab0", "x217-110000-ab05", "1217_110000-ab05"] {
            assert!(!is_job_id(s), "{s}");
        }
    }

    #[test]
    fn every_state_says_whether_it_has_ended_and_the_end_list_agrees() {
        // the end states by name, written out here: the states a job does not leave
        let over = ["done", "check-no", "badsetup", "failed", "stopped", "lost", "skipped", "cancelled"];
        for s in JobState::ALL {
            assert_eq!(s.has_ended(), over.contains(&s.as_str()), "{s:?}");
            assert_eq!(s.has_ended(), ENDED.contains(&s.as_str()), "{s:?}");
        }
        let r = JobRecord::parse(r#"{"id":"a","state":"from-a-newer-build"}"#).unwrap();
        assert_eq!(r.has_ended_value(), Value::Null);
    }

    #[test]
    fn the_live_list_and_the_pages_job_lanes_are_the_states_lanes() {
        let words = |want: Lane| JobState::ALL.into_iter().filter(|s| s.lane() == Some(want)).map(JobState::as_str).collect::<std::collections::BTreeSet<_>>();
        for s in JobState::ALL {
            assert_eq!(s.lane().is_some(), LIVE.contains(&s.as_str()), "{s:?}");
        }
        let page = include_str!("../../web/index.html");
        let line = page.lines().find_map(|l| l.trim().strip_prefix("window.JOB_LANES = ")).expect("the page's JOB_LANES line");
        let lanes: std::collections::BTreeMap<&str, std::collections::BTreeSet<&str>> = serde_json::from_str(line.trim_end_matches(';')).unwrap();
        let want = [("running", words(Lane::Running)), ("paused", words(Lane::Paused)), ("queued", words(Lane::Queued))];
        assert_eq!(lanes, want.into_iter().collect());
    }

    #[test]
    fn live_states() {
        let r = JobRecord::parse(r#"{"id":"a","state":"queued"}"#).unwrap();
        assert!(r.is_live());
        let r = JobRecord::parse(r#"{"id":"a","state":"held"}"#).unwrap();
        assert!(!r.is_live());
    }
}
