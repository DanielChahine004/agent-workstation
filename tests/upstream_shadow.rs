//! Shadow mode (design section 4) for the upstream watch: nothing writes, nothing is sent. One test in its own process, because the
//! flag is process-wide and cannot be cleared.

use job::web::upstream::ci::{CiJob, CiTriage};
use job::web::upstream::courier::{Delivery, Unwired};
use job::web::upstream::ghcli::GhApi;
use job::web::upstream::github::GitHub;
use job::web::upstream::watch::{HttpGet, UpstreamWatch};
use serde_json::{json, Value};
use std::sync::Arc;

struct NoGh;

impl GhApi for NoGh {
    fn graphql(&self, _: &str) -> Result<Value, String> {
        Ok(json!({"viewer": {"login": "me"}, "open": {"nodes": []}, "recent": {"nodes": []}, "requested": {"nodes": []}}))
    }
    fn rest_list(&self, _: &str) -> Result<Value, String> {
        Ok(json!([]))
    }
    fn read(&self, _: &[String]) -> Result<String, String> {
        Ok("[]".into())
    }
}

struct NoHttp;

impl HttpGet for NoHttp {
    fn get(&self, u: &str) -> Result<String, String> {
        Err(format!("no request expected: {u}"))
    }
}

fn snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()).map(|e| (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap())).collect();
    v.sort();
    v
}

#[test]
fn in_shadow_mode_the_upstream_watch_writes_nothing() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("upstream_shadow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("upstream_watch.json"), r#"{"last": null, "items": {}, "news": [{"id": "0123456789ab", "t": 1, "read": false}]}"#).unwrap();
    std::fs::write(dir.join("github.json"), r#"{"needs": [], "waiting": [], "recent": [], "ci": [], "login": "me", "counts": {"needs": 0, "open": {}}}"#).unwrap();
    let before = snapshot(&dir);
    job::core::state::set_shadow();

    // the configured ledger command is not run: /api/bugs serves "preview: not run"
    let ran = dir.join("ledger-ran");
    let script = dir.join("ledger.sh");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\necho '{{\"entries\": []}}'\n", ran.display())).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (_, body) = job::web::upstream::ledger::BugLedger::new(Some(script.to_str().unwrap())).get();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"error": "preview: not run"}));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!ran.exists(), "the ledger command ran in shadow mode");
    std::fs::remove_file(&script).unwrap();

    let w = UpstreamWatch::new(&dir, Box::new(|| Ok((vec![], vec![]))), Arc::new(NoGh), Arc::new(NoHttp), Arc::new(Unwired), None);
    assert!(w.mark_seen("0123456789ab").unwrap_err().contains("shadow mode"));
    assert!(w.poll(1.0, &[]).unwrap_err().contains("shadow mode"));
    let g = GitHub::new(&dir, Arc::new(NoGh), None);
    assert_eq!(g.mark_seen("o/r", 1, 5.0).0, 404, "no such pull request: nothing to write");
    assert!(g.poll(1.0), "GitHub answered; the cache could not be saved, which is said on stderr");
    let tri = CiTriage::new(
        dir.join("ci_triage.json"),
        Box::new(|_, _| Ok(vec![CiJob { id: json!(1), name: "n".into(), url: "u".into(), actions: false, reason: None }])),
        Box::new(|_, _| Ok(String::new())),
        Box::new(|_| (Delivery::Sent, String::new())),
        Box::new(|_| {}),
    );
    let item = json!({"repo": "o/r", "number": 1, "sha": "a".repeat(40), "ci": "failing"});
    tri.check(&[item], "me");
    assert_eq!(snapshot(&dir), before, "a file changed");
}
