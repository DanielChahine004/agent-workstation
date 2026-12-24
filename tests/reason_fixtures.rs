//! The failure reason of ten real failed jobs (log tails with paths and names replaced, `tests/fixtures/reason/records.json`).
//! Expected values: read off each log by hand; the old reason of each is in the comment.

use job::run::reason::failure_reason;
use serde_json::Value;

#[test]
fn real_failed_records_get_the_line_that_says_what_failed() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/reason/records.json");
    let all: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let none = "no error line found";
    let want = [
        // no reason was recorded
        ("no_reason_ninja", "ninja: build stopped: subcommand failed."),
        ("no_reason_render", "render FAILED (exit 1): no video copied back; see /home/u/talks/talk_b/run.log"),
        ("no_reason_traceback", "FileExistsError: [Errno 17] File exists: '/home/u/Code/proj_b/tools' -> '/tmp/projb_mut/tools'"),
        ("no_reason_silent", none),
        // "library ready (6s)" and "library ready (1s)" were recorded
        ("ready_6s", none),
        ("ready_1s", none),
        // a line of dumped source code was recorded
        ("dumped_source", "run_tests: 1220 tests (1 skipped) in 166 units, 1207 expected; 303.4 s wall on 22 workers; FAILED: 1 units failed, counts differ from the stored ones."),
        // a real shell error that names the command must still count
        ("shell_names_command", "/bin/bash: line 1: /tmp/scratch/checks/all.sh: No such file or directory"),
        // the last plain line of a script's output was recorded; "no JavaScript error" is no error
        ("zero_errors", none),
        ("env_split_path", "env: ‘Files/Quarto/bin:/mnt/c/Program’: No such file or directory"),
    ];
    assert_eq!(all.as_object().unwrap().len(), want.len());
    let mut wrong = Vec::new();
    for (name, line) in want {
        let r = &all[name];
        let log: Vec<&str> = r["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        let cmds: Vec<&str> = [&r["cmd"], &r["run_cmd"]].into_iter().filter_map(Value::as_str).collect();
        let got = failure_reason(&log.join("\n"), 160, "12.0 GB", &cmds).0;
        if got != line {
            wrong.push(format!("{name}: got {got:?}, want {line:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
