//! The away rule natively (design section 11, question 2): the machine's `away.py` (`away_on`, `away_return`) and the Rust rule
//! answer the same 20 inputs equally. The path of `away.py` comes from `JOB_AWAY_PY`; without the variable the test skips and prints
//! why (a skip is not a pass), so plain `cargo test` is clean on any machine. A variable that names a missing file fails the test.

use job::core::away::{away_on, away_return};
use jiff::civil::DateTime;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The path in `JOB_AWAY_PY`, or None when the variable is not set.
fn away_py() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("JOB_AWAY_PY")?);
    assert!(p.exists(), "JOB_AWAY_PY names {}, which does not exist", p.display());
    Some(p)
}

/// (file content as bytes or None for a missing file, now as naive local time)
fn inputs() -> Vec<(Option<Vec<u8>>, &'static str)> {
    let t = |s: &str| Some(s.as_bytes().to_vec());
    vec![
        (None, "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09 18:00\n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09 18:00\n"), "2026-12-09T18:00:00"),
        (t("Return: 2026-12-09 18:00\n"), "2026-12-09T17:59:59"),
        (t("Return: 2026-12-09 18:00\nnote under it\n"), "2026-12-10T00:00:00"),
        (t("Return: 2026-12-09T7:05"), "2026-12-09T07:04:59"),
        (t("Return:2026-12-09 07:05\r\nmore\r\n"), "2026-12-09T07:05:00"),
        (t("\u{feff}Return: 2026-12-09 18:00\n"), "2026-12-09T12:00:00"),
        (t("Return:   2026-12-09 18:00   \n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09 18:00 extra\n"), "2026-12-09T12:00:00"),
        (t("return: 2026-12-09 18:00\n"), "2026-12-09T12:00:00"),
        (t("\nReturn: 2026-12-09 18:00\n"), "2026-12-09T12:00:00"),
        (t(""), "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09\n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09 24:00\n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-02-30 10:00\n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-13-01 10:00\n"), "2026-12-09T12:00:00"),
        (t("Return: 2026-12-09 18:60\n"), "2026-12-09T12:00:00"),
        (t("Return: 2099-01-01 00:00\r"), "2026-12-09T12:00:00"),
        (Some(vec![b'R', b'e', b't', b'u', b'r', b'n', b':', b' ', 0xff, b'\n']), "2026-12-09T12:00:00"),
    ]
}

/// What the two sides report: the return time as text (or null), the error flag, and on/off.
fn rust_answer(content: &Option<Vec<u8>>, now: &str, dir: &Path, i: usize) -> Value {
    let p = dir.join(format!("away-{i}.md"));
    if let Some(c) = content {
        std::fs::write(&p, c).unwrap();
    }
    let now: DateTime = now.parse().unwrap();
    match away_return(&p) {
        Ok(r) => json!({"return": r.map(|d| d.strftime("%Y-%m-%d %H:%M").to_string()), "error": false, "on": away_on(r, now)}),
        Err(_) => json!({"return": null, "error": true, "on": false}),
    }
}

const PY: &str = r#"
import importlib.util, json, sys
from datetime import datetime
spec = importlib.util.spec_from_file_location("hooks_away", sys.argv[1])
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
out = []
for path, now in json.load(sys.stdin):
    n = datetime.fromisoformat(now)
    try:
        r = m.away_return(path)
        out.append({"return": r.strftime("%Y-%m-%d %H:%M") if r else None, "error": False, "on": m.away_on(n, path)})
    except m.AwayFileError:
        out.append({"return": None, "error": True, "on": False})
print(json.dumps(out))
"#;

#[test]
fn the_machines_away_py_and_the_rust_rule_answer_20_inputs_equally() {
    let Some(py_path) = away_py() else {
        eprintln!("SKIPPED the_machines_away_py_and_the_rust_rule_answer_20_inputs_equally: JOB_AWAY_PY is not set (set it to the machine's hooks/away.py)");
        return;
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("away_rule");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ins = inputs();
    assert_eq!(ins.len(), 20);
    let rust: Vec<Value> = ins.iter().enumerate().map(|(i, (c, n))| rust_answer(c, n, &dir, i)).collect();
    let args: Vec<Value> = ins.iter().enumerate().map(|(i, (_, n))| json!([dir.join(format!("away-{i}.md")).display().to_string(), n])).collect();
    let mut child = Command::new("python3").args(["-I", "-c", PY]).arg(py_path).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().expect("python3 runs");
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), serde_json::to_string(&args).unwrap().as_bytes()).unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "away.py failed: {}", String::from_utf8_lossy(&o.stderr));
    let py: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    for (i, (r, p)) in rust.iter().zip(&py).enumerate() {
        assert_eq!(r, p, "input {i}: {:?} at {}", ins[i].0.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()), ins[i].1);
    }
    // the 20 cover both answers and both kinds of error
    assert!(py.iter().any(|a| a["on"] == json!(true)) && py.iter().any(|a| a["error"] == json!(true)) && py.iter().any(|a| a["return"].is_null() && a["error"] == json!(false)));
}
