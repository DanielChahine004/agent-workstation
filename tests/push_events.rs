//! The push add-on's notifier against Python's: `data/push/cases.json` holds status samples and what job.py's `Notifier` pushes for
//! them (made by `data/push/gen_expected.py`, which imports `~/opt/jobs/job.py` read only). Each sample goes to the Rust notifier; the
//! title, body, tag, kind, url, open_url and job of every push must equal Python's, in order.

mod common;

use job::push::notify::Notifier;
use job::push::store::{self, Store};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/push")
}

fn store(name: &str) -> (Arc<Store>, common::Tmp) {
    let dir = common::tmp(format!("push_events/{name}"));
    store::init(&dir, None, "https://dash.example").unwrap();
    let s = Store::open(&dir).unwrap();
    let k = job::push::crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat());
    s.upsert("https://push.example/one", &k, &job::push::crypto::b64u(&[2u8; 16]), "test", None, None).unwrap();
    (Arc::new(s), dir)
}

#[test]
fn rust_notifier_pushes_what_python_pushes() {
    let log = data().join("job.log").display().to_string();
    let raw = std::fs::read_to_string(data().join("cases.json")).unwrap().replace("@LOG@", &log);
    let cases: Vec<Value> = serde_json::from_str(&raw).unwrap();
    assert!(cases.len() >= 19, "{} cases", cases.len());
    let mut pushes = 0;
    for c in &cases {
        let name = c["name"].as_str().unwrap();
        let (s, _dir) = store(name);
        let mut n = Notifier::new(s);
        for (i, step) in c["steps"].as_array().unwrap().iter().enumerate() {
            n.step(&step["status"], step["now"].as_f64().unwrap());
            let got: Vec<Value> = std::mem::take(&mut n.out).into_iter().map(|m| m.payload).collect();
            assert_eq!(Value::Array(got), step["expect"], "case {name}, step {i}");
            pushes += step["expect"].as_array().unwrap().len();
        }
    }
    assert!(pushes >= 20, "only {pushes} pushes were compared");
}

#[test]
fn nothing_goes_out_when_nobody_is_subscribed_or_everybody_snoozes() {
    let raw = std::fs::read_to_string(data().join("cases.json")).unwrap().replace("@LOG@", &data().join("job.log").display().to_string());
    let cases: Vec<Value> = serde_json::from_str(&raw).unwrap();
    let c = cases.iter().find(|c| c["name"] == "job_failed").unwrap();
    let (s, _dir) = store("snoozed");
    s.update("https://push.example/one", serde_json::json!({"snooze_until": 4_000_000_000i64}).as_object().unwrap()).unwrap();
    let mut n = Notifier::new(Arc::clone(&s));
    for step in c["steps"].as_array().unwrap() {
        n.step(&step["status"], step["now"].as_f64().unwrap());
    }
    assert!(n.out.is_empty(), "a snoozed device is not pushed to");
    // a device that does not want the kind
    s.update("https://push.example/one", serde_json::json!({"snooze_until": 0, "kinds": ["idle"]}).as_object().unwrap()).unwrap();
    let mut n = Notifier::new(s);
    for step in c["steps"].as_array().unwrap() {
        n.step(&step["status"], step["now"].as_f64().unwrap());
    }
    assert!(n.out.is_empty(), "a device that did not choose `job` is not pushed a job");
}

/// A status sample with the low-disk notices `warned`.
fn warned(list: Value) -> Value {
    serde_json::json!({"machine": {"disks": {"warned": list}}})
}

#[test]
fn a_disk_warning_is_pushed_once_per_crossing_also_past_a_restart_of_the_add_on() {
    let (s, _dir) = store("disk_warn");
    let text = "C: has 54.2 GB free (line 55 GB). The Linux disk file is 566 GB. Pick a time to compact it.";
    let one = warned(serde_json::json!([{"disk": "C:", "warned_at": 100.0, "notice": text}]));
    let mut n = Notifier::new(Arc::clone(&s));
    n.step(&one, 100.0); // the first sample: this notice does not wait for priming
    assert_eq!(n.out.len(), 1);
    assert_eq!((n.out[0].payload["title"].as_str(), n.out[0].payload["body"].as_str(), n.out[0].payload["tag"].as_str()), (Some("Disk space low"), Some(text), Some("disk-C:")));
    n.out.clear();
    for i in 0..10 {
        n.step(&one, 101.0 + f64::from(i));
    }
    assert!(n.out.is_empty());
    // the words follow the disk's reading: a changed figure is the same crossing
    n.step(&warned(serde_json::json!([{"disk": "C:", "warned_at": 100.0, "notice": "C: has 41.6 GB free (line 55 GB)."}])), 150.0);
    assert!(n.out.is_empty(), "a changed figure sends no second push");
    let mut n = Notifier::new(Arc::new(Store::open(&s.dir).unwrap()));
    n.step(&one, 200.0);
    assert!(n.out.is_empty(), "a restart repeats nothing");
    n.step(&warned(serde_json::json!([{"disk": "C:", "warned_at": 900.0, "notice": text}])), 900.0);
    assert_eq!(n.out.len(), 1, "a second crossing is told");
}

#[test]
fn a_disk_warning_nobody_could_get_is_tried_again() {
    let (s, _dir) = store("disk_warn_snoozed");
    s.update("https://push.example/one", serde_json::json!({"snooze_until": 500}).as_object().unwrap()).unwrap();
    let one = warned(serde_json::json!([{"disk": "C:", "warned_at": 100.0, "notice": "x"}]));
    let mut n = Notifier::new(s);
    n.step(&one, 100.0);
    assert!(n.out.is_empty());
    n.step(&one, 600.0);
    assert_eq!(n.out.len(), 1);
}

#[test]
fn a_link_lost_job_is_not_told_as_ended_and_its_real_end_is() {
    let (s, _dir) = store("link_lost");
    let job = |state: &str, fail_kind: Value, ended: Value| serde_json::json!({"jobs": [{"id": "1221-173917-5e74", "state": state, "name": "fit.py", "fail_kind": fail_kind, "ended": ended, "elapsed": 8000}]});
    let mut n = Notifier::new(s);
    n.step(&job("running", Value::Null, Value::Null), 1000.0);
    n.step(&job("link-lost", Value::Null, Value::Null), 1010.0);
    assert!(n.out.is_empty(), "a dropped link is no end");
    n.step(&job("failed", serde_json::json!("broke"), serde_json::json!(5000.0)), 5000.0);
    assert_eq!(n.out.len(), 1, "the end that follows is told");
}

/// A status sample with the VPN's notices.
fn vpn(notices: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"vpn": {"state": "down", "signin_url": "https://vpn.example.org/signin", "notices": notices}})
}

#[test]
fn a_vpn_notice_is_pushed_once_opening_the_map_never_the_signin_page_also_past_a_restart_of_the_add_on() {
    let (s, _dir) = store("vpn_notice");
    let warn = serde_json::json!({"kind": "warn", "t": 1000.0, "text": "The cluster VPN is cut in about 30 min (up 9 h 30 of 10 h)."});
    let drop_ = serde_json::json!({"kind": "drop", "t": 2800.0, "text": "The cluster VPN dropped at 10:00 after 10 h."});
    let mut n = Notifier::new(s.clone());
    n.step(&vpn(serde_json::json!([warn])), 1001.0);
    n.step(&vpn(serde_json::json!([warn])), 1002.0);
    assert_eq!(n.out.len(), 1);
    // an alert is read on a phone, where the VPN cannot be connected: it opens the Map, with or without `reconnect_cmd`
    let p = &n.out[0].payload;
    assert_eq!((p["body"].as_str(), p["url"].as_str(), p["open_url"].as_str(), p["kind"].as_str()), (warn["text"].as_str(), Some("/#vpn"), None, Some("vpn")));
    assert!(!p.to_string().contains("vpn.example.org"), "the sign-in address is in the alert: {p}");
    let mut n = Notifier::new(s);
    n.step(&vpn(serde_json::json!([warn, drop_])), 2801.0);
    n.step(&vpn(serde_json::json!([warn, drop_])), 2802.0);
    assert_eq!(n.out.len(), 1, "only the drop is new");
    assert_eq!(n.out[0].payload["body"].as_str(), drop_["text"].as_str());
}

#[test]
fn with_reconnect_set_up_a_vpn_push_opens_the_dashboard_at_the_button() {
    let (s, _dir) = store("vpn_button");
    let note = serde_json::json!({"kind": "started", "t": 1000.0, "text": "VPN sign-in started at 10:00. Approve on your phone only if you asked for it."});
    let mut st = vpn(serde_json::json!([note]));
    st["vpn"]["reconnect"] = serde_json::json!({"due": true, "last": null});
    let mut n = Notifier::new(s);
    n.step(&st, 1001.0);
    n.step(&st, 1002.0);
    assert_eq!(n.out.len(), 1);
    let p = &n.out[0].payload;
    assert_eq!((p["body"].as_str(), p["url"].as_str(), p["open_url"].as_str(), p["kind"].as_str()), (note["text"].as_str(), Some("/#vpn"), None, Some("vpn")));
}
