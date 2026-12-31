//! The number trail of `job step` (`plan/number_trail.toml`): slots in `--result` and `--found` filled by one resolver call,
//! the bare-number refusal, and `job step sources ID --json`. The project and its resolver are made up; the resolver formats
//! with Python's own `format`, so an expected rounded text is Python's, not this tool's.

mod common;

use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

/// Answers each request from a made table; writes every call's requests to `calls.log`, one JSON list a call.
const RESOLVER: &str = r#"#!/usr/bin/env python3
import json, sys
CELLS = {"yield": "0.3149", "count_col": "13", "name": "north", "bias": "-2.5"}
asked = [json.loads(line) for line in sys.stdin if line.strip()]
open("calls.log", "a").write(json.dumps(asked) + "\n")
bad = False
for q in asked:
    if q["col"] not in CELLS:
        print(json.dumps({"error": "no column " + q["col"]}))
        bad = True
        continue
    cell = CELLS[q["col"]]
    text = format(float(cell), q["fmt"]) if "fmt" in q else cell
    row = q["where"].replace(":", "=") if "where" in q else ("tag " + q["tag"] if "tag" in q else "rows " + q["rows"])
    print(json.dumps({"value": cell if q["col"] == "name" else float(cell), "text": text, "file": q["file"],
                      "commit": "c0ffee1", "blob": "b10b" * 10, "col": q["col"], "row": row}))
sys.exit(1 if bad else 0)
"#;

const Y: &str = "{out/t.csv|where=arm:a|col=yield|fmt=.2f}";

fn switch(resolver: &str, refuse: bool) -> String {
    format!("resolver = {resolver}\nrefuse = {refuse}\nterms = [\"X-7\", \"Widget3\"]\nnouns = [\"paper\", \"step\", \"PR\"]\n")
}

/// A made project with a root step; `toml`: its switch file, if any.
fn project(name: &str, toml: Option<&str>) -> common::Tmp {
    let d = common::tmp(format!("numtrail/{name}"));
    std::fs::create_dir_all(d.join("plan")).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&d).status().unwrap().success());
    std::fs::write(d.join("evidence.txt"), "x").unwrap();
    job::core::exe::write_exe(&d.join("resolve.py"), RESOLVER, 0o755).unwrap();
    good(&d, &["step", "add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "root?", "--title", "The root", "--result", "works", "--file", "evidence.txt"]);
    if let Some(t) = toml {
        std::fs::write(d.join("plan/number_trail.toml"), t).unwrap();
    }
    d
}

fn with(name: &str, refuse: bool) -> common::Tmp {
    project(name, Some(&switch(r#"["./resolve.py"]"#, refuse)))
}

fn job(dir: &Path, args: &[&str]) -> Output {
    common::job_in_home(dir).current_dir(dir).env("JOBS_STATE", dir.join("state")).args(args).output().expect("run job")
}

fn said(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

fn good(dir: &Path, args: &[&str]) -> String {
    let o = job(dir, args);
    assert!(o.status.success(), "{args:?}: {}", said(&o));
    String::from_utf8(o.stdout).unwrap()
}

/// Refused with `want` in the text, and the tree file untouched.
fn refused(dir: &Path, args: &[&str], want: &str) {
    let path = dir.join("plan/tree.jsonl");
    let before = std::fs::read(&path).unwrap();
    let o = job(dir, args);
    assert!(!o.status.success() && said(&o).contains(want), "{args:?}: {:?} {}", o.status.code(), said(&o));
    assert_eq!(std::fs::read(&path).unwrap(), before, "{args:?} changed the file");
}

/// The arguments that add step `id` with this `--result` (and more).
fn add<'a>(id: &'a str, result: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    let mut a = vec!["step", "add", "--id", id, "--parent", "r", "--state", "open", "--short", "q?", "--title", "A step", "--result", result];
    a.extend(more);
    a
}

fn step(dir: &Path, id: &str) -> Value {
    std::fs::read_to_string(dir.join("plan/tree.jsonl")).unwrap().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|s| s["id"] == id).unwrap()
}

fn calls(dir: &Path) -> Vec<Value> {
    match std::fs::read_to_string(dir.join("calls.log")) {
        Ok(t) => t.lines().map(|l| serde_json::from_str(l).unwrap()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn slots_are_filled_by_one_call_stored_and_printed() {
    let d = with("fill", true);
    let found = "{out/t.csv|tag=base|col=count_col} of {count:20} at {setting:150 MeV} from {{x}} {out/t.csv|tag=base|rows=data.rows|col=name}";
    // the template is over the 32 characters of a result; the filled text is under them
    let out = good(&d, &add("a", "yield {out/t.csv|where=arm:a|col=yield|fmt=.2f} mm", &["--found", found]));
    assert_eq!(out, "added a\n\
        yield 0.31 mm\n\
        0.31  <-  yield, arm=a  (out/t.csv)\n\
        13 of 20 at 150 MeV from {x} north\n\
        13  <-  count_col, tag base  (out/t.csv)\n\
        north  <-  name, tag base  (out/t.csv)\n");
    let s = step(&d, "a");
    assert_eq!((s["result"].as_str(), s["found"].as_str()), (Some("yield 0.31 mm"), Some("13 of 20 at 150 MeV from {x} north")));
    assert_eq!(s["number_trail"]["result"]["template"], "yield {out/t.csv|where=arm:a|col=yield|fmt=.2f} mm");
    assert_eq!(s["number_trail"]["found"]["template"], found);
    assert_eq!(
        calls(&d),
        [json!([
            {"slot": Y, "file": "out/t.csv", "where": "arm:a", "col": "yield", "fmt": ".2f"},
            {"slot": "{out/t.csv|tag=base|col=count_col}", "file": "out/t.csv", "tag": "base", "col": "count_col"},
            {"slot": "{out/t.csv|tag=base|rows=data.rows|col=name}", "file": "out/t.csv", "tag": "base", "rows": "data.rows", "col": "name"},
        ])]
    );
}

#[test]
fn marked_slots_print_their_last_field_and_call_no_resolver() {
    let d = with("marks", true);
    let found = "{count:12} on {date:2026-12-27}, {paper:10.1000/abc|Table 2|0.31}";
    let out = good(&d, &add("a", "ok", &["--found", found]));
    assert_eq!(out, "added a\n12 on 2026-12-27, 0.31\n");
    assert_eq!(step(&d, "a")["number_trail"], json!({"found": {"template": found, "sources": []}}));
    assert!(calls(&d).is_empty());
}

#[test]
fn an_unknown_slot_writes_nothing() {
    let d = with("unknown", false);
    for bad in ["{out/t.csv}", "{total:3}", "{out/t.csv|col=yield}", "{out/t.csv|where=arm:a}", "{out/t.csv|where=arm:a|tag=t|col=yield}", "{out/t.csv|where=arm|col=yield}",
                "{out/t.csv|tag=t|col=yield|x=1}", "{paper:10.1000/abc|0.31}", "{count:}", "open {", "close }"] {
        refused(&d, &add("a", bad, &[]), "slot");
    }
    assert!(calls(&d).is_empty());
}

#[test]
fn rows_is_a_key_that_only_adds_to_where_or_tag() {
    let d = with("rows", false);
    for bad in ["{out/t.csv|rows=data.rows|col=yield}", "{out/t.csv|where=arm:a|tag=t|col=yield}", "{out/t.csv|where=arm:a|tag=t|rows=data.rows|col=yield}"] {
        refused(&d, &add("a", bad, &[]), "unknown slot");
    }
    assert!(calls(&d).is_empty());
    let slot = "{out/t.csv|where=arm:a|rows=data.rows|col=count_col}";
    good(&d, &add("a", slot, &[]));
    assert_eq!(calls(&d), [json!([{"slot": slot, "file": "out/t.csv", "where": "arm:a", "rows": "data.rows", "col": "count_col"}])]);
}

#[test]
fn a_bare_number_is_refused_only_when_the_file_says_so() {
    let d = with("bare", true);
    refused(&d, &add("a", "error 0.31 mm", &[]), "bare number \"0.31\"");
    refused(&d, &add("a", "fine", &["--found", "3x faster"]), "bare number \"3x\"");
    refused(&d, &add("a", "about 40 %", &[]), "{count:}, {date:}, {setting:} or {paper:}");
    for text in ["(0.31)", "0.31,", "0.31mm", "sigma=0.5", "1e-5"] {
        refused(&d, &add("a", text, &[]), "bare number");
    }
    good(&d, &add("n", "Paper 1", &["--found", "run3.json g2_set results/a1.csv"]));
    good(&d, &add("a", "X-7 in step 3, `9` runs", &[]));
    refused(&d, &["step", "set", "a", "--result", "9 of 13"], "bare number \"9\"");
    // only --result and --found are checked
    good(&d, &["step", "set", "a", "--tried", "9 of 13"]);
    let lax = with("lax", false);
    good(&lax, &add("a", "error 0.31 mm", &[]));
    assert!(step(&lax, "a").get("number_trail").is_none());
}

#[test]
fn a_failing_resolver_is_named_and_nothing_is_written() {
    let answer = |line: &str, code: u8| format!(r#"["sh", "-c", "cat >/dev/null; echo '{}'; exit {code}"]"#, line.replace('"', "\\\""));
    let ok = r#"{"value":1,"text":"1","file":"f","commit":"c","blob":"b","col":"c","row":"r"}"#;
    let cases: [(&str, String, &str); 10] = [
        ("missing", r#"["./nothing-here"]"#.into(), "No such file"),
        ("noexec", r#"["./evidence.txt"]"#.into(), "Permission denied"),
        ("notjson", answer("oops", 0), "not JSON"),
        ("short", answer(r#"{"value":1,"text":"1"}"#, 0), "missing field"),
        ("error", answer(r#"{"error":"no such row"}"#, 1), "no such row"),
        ("error0", answer(r#"{"error":"no such row"}"#, 0), "exit 0"),
        ("one1", answer(ok, 1), "exit 1"),
        ("crash", r#"["sh", "-c", "echo boom >&2; exit 2"]"#.into(), "boom"),
        ("silent", r#"["true"]"#.into(), "0 lines for 1 slot"),
        ("slow", r#"["sleep", "60"]"#.into(), "timed out after 20 s"),
    ];
    for (name, resolver, want) in cases {
        let d = project(&format!("fail-{name}"), Some(&switch(&resolver, false)));
        refused(&d, &add("a", Y, &[]), want);
    }
}

#[test]
fn a_bad_switch_file_is_refused() {
    for (name, toml, want) in [
        ("nokey", "resolver = [\"true\"]\nrefuse = true\nterms = []\n".to_string(), "nouns"),
        ("extra", switch("[\"true\"]", true) + "extra = 1\n", "extra"),
        ("empty", switch("[]", true), "resolver"),
    ] {
        let d = project(&format!("toml-{name}"), Some(&toml));
        refused(&d, &add("a", "fine", &[]), want);
    }
}

#[test]
fn without_the_switch_file_only_a_slot_is_refused() {
    let d = project("none", None);
    for slot in [Y, "{count:12}", "{paper:10.1000/abc|Table 2|0.31}"] {
        refused(&d, &add("a", slot, &[]), "this project has no number trail");
    }
    // braces that are no slot, and bare numbers, are written as they are given
    assert_eq!(good(&d, &add("a", "0.31 mm {a,b} {{x}} }", &[])), "added a\n");
    let s = step(&d, "a");
    assert_eq!(s["result"], "0.31 mm {a,b} {{x}} }");
    assert!(s.get("number_trail").is_none());
}

#[test]
fn sources_lists_what_is_stored_and_a_new_text_replaces_it() {
    let d = with("sources", true);
    good(&d, &add("a", Y, &["--found", "n {out/t.csv|tag=t|col=count_col}"]));
    let sources = |id: &str| serde_json::from_str::<Value>(&good(&d, &["step", "sources", id, "--json"])).unwrap();
    let y = json!({"field": "result", "slot": Y, "value": 0.3149, "text": "0.31", "file": "out/t.csv", "commit": "c0ffee1", "blob": "b10b".repeat(10), "col": "yield", "row": "arm=a"});
    let n = json!({"field": "found", "slot": "{out/t.csv|tag=t|col=count_col}", "value": 13.0, "text": "13", "file": "out/t.csv", "commit": "c0ffee1", "blob": "b10b".repeat(10), "col": "count_col", "row": "tag t"});
    assert_eq!(sources("a"), json!([y, n]));
    assert_eq!(sources("r"), json!([]));
    // a write of another field keeps them
    good(&d, &["step", "set", "a", "--tried", "a thing"]);
    assert_eq!(sources("a"), json!([y, n]));
    assert_eq!(good(&d, &["step", "set", "a", "--found", "none"]), "set a\n");
    assert_eq!(sources("a"), json!([y]));
    good(&d, &["step", "set", "a", "--result", "none"]);
    assert!(step(&d, "a").get("number_trail").is_none());
    refused(&d, &["step", "sources", "zz", "--json"], "zz");
    refused(&d, &["step", "sources", "a"], "--json");
}

#[test]
fn a_dry_run_shows_the_filled_step_and_writes_nothing() {
    let d = with("dry", true);
    let before = std::fs::read(d.join("plan/tree.jsonl")).unwrap();
    let out = good(&d, &add("a", Y, &["--dry-run"]));
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["result"], "0.31");
    assert_eq!(std::fs::read(d.join("plan/tree.jsonl")).unwrap(), before);
}
