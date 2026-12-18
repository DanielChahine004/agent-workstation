//! The push add-on's notifier against Python's: `data/push/cases.json` holds status samples and what job.py's `Notifier` pushes for
//! them (made by `data/push/gen_expected.py`, which imports `~/opt/jobs/job.py` read only). Each sample goes to the Rust notifier; the
//! title, body, tag, kind, url, open_url and job of every push must equal Python's, in order.

use job::push::notify::Notifier;
use job::push::store::{self, Store};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/push")
}

fn store(name: &str) -> Arc<Store> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("push_events").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    store::init(&dir, None, "https://dash.example").unwrap();
    let s = Store::open(&dir).unwrap();
    let k = job::push::crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat());
    s.upsert("https://push.example/one", &k, &job::push::crypto::b64u(&[2u8; 16]), "test", None, None).unwrap();
    Arc::new(s)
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
        let mut n = Notifier::new(store(name));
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
    let s = store("snoozed");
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
