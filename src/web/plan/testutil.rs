//! Test helpers: the Python reference files of `compat/plan/reference` and a JSON comparison that tells an integer from a float.

use serde_json::Value;
use std::path::PathBuf;

pub fn reference_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("compat/plan/reference")
}

/// The home folder the Python reference's path patterns name (`reference/home.json`).
pub fn reference_home() -> PathBuf {
    PathBuf::from(load("home.json")["home"].as_str().expect("home.json names a home folder"))
}

pub fn load(name: &str) -> Value {
    let p = reference_dir().join(name);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) => panic!("{}: {e}", p.display()),
    };
    match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => panic!("{}: {e}", p.display()),
    }
}

fn is_float(n: &serde_json::Number) -> bool {
    let s = n.to_string();
    s.contains('.') || s.contains('e') || s.contains('E')
}

/// Every difference between `got` and `want` (numbers by value within 1e-9 relative, and integer against float is a difference).
pub fn diffs(got: &Value, want: &Value, path: &str, out: &mut Vec<String>) {
    match (got, want) {
        (Value::Number(a), Value::Number(b)) => {
            let (x, y) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            if is_float(a) != is_float(b) {
                out.push(format!("{path}: {a} and {b} differ in kind (integer or float)"));
            } else if (x - y).abs() > 1e-9 * x.abs().max(y.abs()).max(1.0) {
                out.push(format!("{path}: {a} != {b}"));
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) => diffs(x, y, &format!("{path}.{k}"), out),
                    (Some(_), None) => out.push(format!("{path}.{k}: not in the reference")),
                    (None, _) => out.push(format!("{path}.{k}: missing")),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                out.push(format!("{path}: {} items, the reference has {}", a.len(), b.len()));
            }
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                diffs(x, y, &format!("{path}[{i}]"), out);
            }
        }
        _ if got == want => {}
        _ => out.push(format!("{path}: {got} != {want}")),
    }
}

pub fn same(got: &Value, want: &Value, what: &str) {
    let mut out = vec![];
    diffs(got, want, "", &mut out);
    assert!(out.is_empty(), "{what}:\n{}", out.join("\n"));
}
