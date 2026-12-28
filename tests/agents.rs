//! The agents scan against Python's own answer on the same made-up Claude home (`tests/data/agents/`, golden made by
//! `tools/agents_golden.py` from the Python workstation at its main commit). No real Claude session, no real home: the fixture is
//! copied into `/dev/shm` (a path with no tmp, plan or scratch part, which the Python rules would read as notes), and its registry
//! files are named by the pids of `sleep` processes this test starts.


#![cfg_attr(not(target_os = "linux"), allow(dead_code))] // helpers only the Linux-gated tests use
use job::agents::project::Places;
use job::agents::scan::Agents;
use job::core::config::Config;
use job::core::state::State;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;

mod common;
use common::{home_fixture, Fixture, NOW};

fn fixture(name: &str) -> (Fixture, Arc<Places>, Agents) {
    let f = home_fixture(name);
    let h = f.home.to_string_lossy().into_owned();
    let st = f.dir.join("state").to_string_lossy().into_owned();
    let env = move |n: &str| match n {
        "HOME" => Some(h.clone()),
        "JOBS_STATE" => Some(st.clone()),
        _ => None,
    };
    let cfg = Config::parse(None, "test", &env).unwrap();
    std::fs::create_dir_all(&cfg.state_dir).unwrap();
    let places = Arc::new(Places::from_config(&cfg, &f.home));
    let agents = Agents::new(places.clone(), State::new(&cfg.state_dir));
    (f, places, agents)
}

fn pids(f: &Fixture) -> Vec<u32> {
    f.sleepers.iter().map(Child::id).collect()
}

fn same(path: &str, got: &Value, want: &Value, out: &mut Vec<String>) {
    match (got, want) {
        (Value::Object(a), Value::Object(b)) => {
            for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) => same(&format!("{path}.{k}"), x, y, out),
                    (Some(_), None) => out.push(format!("{path}.{k}: sent, not in Python's answer")),
                    (None, Some(_)) => out.push(format!("{path}.{k}: missing")),
                    (None, None) => unreachable!(),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                out.push(format!("{path}: {} items, Python has {}", a.len(), b.len()));
            }
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                same(&format!("{path}[{i}]"), x, y, out);
            }
        }
        (Value::Number(a), Value::Number(b)) => {
            let (x, y) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            if (x - y).abs() > 1e-6 {
                out.push(format!("{path}: {x} != Python's {y}"));
            }
        }
        (a, b) => {
            if a != b {
                out.push(format!("{path}: {a} != Python's {b}"));
            }
        }
    }
}

// Linux only: Python's answer was made on Linux, and a longer home path on macOS cuts the recent arguments earlier
#[cfg(target_os = "linux")]
#[test]
fn the_scan_answers_as_python_does() {
    let (f, _places, agents) = fixture("agents");
    let jobs: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/jobs.json")).unwrap()).unwrap();
    agents.scan(&jobs, NOW);
    let (recs, coll) = agents.scan(&jobs, NOW + 3.0);
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/golden.json")).unwrap()).unwrap();
    // the pids and the home folder are this run's: put the golden's placeholders in their place
    let names = ["a", "b", "c"];
    let mut text = serde_json::to_string(&json!({"agents": recs, "collisions": coll})).unwrap().replace(&f.home.to_string_lossy().to_string(), "@HOME@");
    for (i, p) in pids(&f).iter().enumerate() {
        text = text.replace(&format!("\"pid\":{p}"), &format!("\"pid\":\"<pid-{}>\"", names[i]));
    }
    let mut got: Value = serde_json::from_str(&text).unwrap();
    let mut want = json!({"agents": golden["agents"], "collisions": golden["collisions"]});
    for v in [&mut got, &mut want] {
        v["agents"].as_array_mut().unwrap().sort_by_key(|a| a["id"].as_str().unwrap().to_string());
    }
    // Python's `status_since` is counted from its own clock, `cache_expires` and the like from the fixture: both use NOW + 3
    let mut diffs = vec![];
    same("", &got, &want, &mut diffs);
    assert!(diffs.is_empty(), "{} differences from Python:\n{}", diffs.len(), diffs.join("\n"));
}

#[test]
fn a_session_whose_process_ended_stays_listed_as_idle() {
    let (mut f, _p, agents) = fixture("gone");
    let (before, _) = agents.scan(&[], NOW);
    assert_eq!(before.len(), 2);
    let mut s = f.sleepers.remove(0); // session "a"
    s.kill().unwrap();
    s.wait().unwrap();
    let (after, _) = agents.scan(&[], NOW + 10.0);
    let gone: Vec<&Value> = after.iter().filter(|r| r["closed"] == true).collect();
    assert_eq!(gone.len(), 1, "{after:?}");
    assert_eq!((gone[0]["status"].as_str(), gone[0]["pid"].is_null(), gone[0]["needs_you"].as_bool()), (Some("idle"), true, Some(false)));
    assert_eq!(after.len(), 2);
}

#[test]
fn a_session_open_in_two_processes_keeps_its_claude_link() {
    // 24 Dec 2026: the app opened a session a second time; the process without a link won by its file name, and the card lost its button
    let (f, _p, agents) = fixture("twice");
    let reg = f.home.join(".claude/sessions");
    let files: Vec<_> = pids(&f).iter().map(|p| reg.join(format!("{p}.json"))).collect();
    let read = |p: &Path| serde_json::from_str::<Value>(&std::fs::read_to_string(p).unwrap()).unwrap();
    let id = read(&files[0])["sessionId"].clone();
    for (round, linked) in [0usize, 1].into_iter().enumerate() {
        for (i, p) in files.iter().enumerate() {
            let mut d = read(p);
            d["sessionId"] = id.clone();
            d["bridgeSessionId"] = if i == linked { json!("session_linked") } else { Value::Null };
            std::fs::write(p, d.to_string()).unwrap();
        }
        let (rows, _) = agents.scan(&[], NOW + 10.0 * (round + 1) as f64);
        let row: Vec<&Value> = rows.iter().filter(|r| r["id"] == id).collect();
        assert_eq!(row.len(), 1, "one card for the session");
        assert_eq!(row[0]["open_url"], "https://claude.ai/code/session_linked", "the link is in file {linked}");
        assert_eq!(row[0]["pid"], pids(&f)[linked]);
    }
}

#[test]
fn of_two_copies_of_a_session_the_one_that_waits_for_the_user_is_shown() {
    // 24 Dec 2026: the selector was up in the desktop app's copy, and the card opened the linked copy, where no question was
    let (f, _p, agents) = fixture("twicewait");
    let reg = f.home.join(".claude/sessions");
    let files: Vec<_> = pids(&f).iter().map(|p| reg.join(format!("{p}.json"))).collect();
    let read = |p: &Path| serde_json::from_str::<Value>(&std::fs::read_to_string(p).unwrap()).unwrap();
    let id = read(&files[0])["sessionId"].clone();
    for (round, (waits, answered)) in [(0usize, false), (1, false), (1, true)].into_iter().enumerate() {
        for (i, p) in files.iter().enumerate() {
            let mut d = read(p);
            d["sessionId"] = id.clone();
            d["status"] = json!(if i == waits && !answered { "waiting" } else { "idle" });
            d["bridgeSessionId"] = if i == waits { Value::Null } else { json!("session_linked") };
            std::fs::write(p, d.to_string()).unwrap();
        }
        let (rows, _) = agents.scan(&[], NOW + 10.0 * (round + 1) as f64);
        let row = rows.iter().find(|r| r["id"] == id).unwrap();
        let shown = if answered { 1 - waits } else { waits };
        assert_eq!(row["pid"], pids(&f)[shown], "waits {waits}, answered {answered}");
        assert_eq!(row["open_url"].is_null(), !answered, "no link that opens the wrong copy");
    }
}

#[test]
fn a_registry_file_that_cannot_be_parsed_is_an_agent_row_with_its_error_and_the_other_agents_stay() {
    // stage 5 merge review 2: a damaged session file left its agent out of the list with no word anywhere
    let (f, _p, agents) = fixture("badreg");
    let (before, _) = agents.scan(&[], NOW);
    assert_eq!(before.len(), 2);
    let sessions = std::fs::read_dir(&f.home).unwrap().map(|e| e.unwrap().path()).chain(std::fs::read_dir(f.home.join(".claude")).into_iter().flatten().map(|e| e.unwrap().path())).find(|p| p.ends_with("sessions")).expect("the fixture has a sessions folder");
    let bad = sessions.join("2.json");
    std::fs::write(&bad, r#"{"pid":2,"sessionId":"#).unwrap();
    let (after, _) = agents.scan(&[], NOW + 10.0);
    assert_eq!(after.iter().filter(|r| r["error"].is_null()).count(), 2, "the good agents stay: {after:?}");
    let row = after.iter().find(|r| !r["error"].is_null()).expect("the damaged file is a row");
    let e = row["error"].as_str().unwrap();
    assert!(e.contains(&bad.display().to_string()) && e.contains("not valid JSON"), "{e}");
    assert_eq!(row["status"], "error");
    // whole again: the row goes
    std::fs::remove_file(&bad).unwrap();
    let (again, _) = agents.scan(&[], NOW + 20.0);
    assert!(again.iter().all(|r| r["error"].is_null()), "{again:?}");
}

fn find_files(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            find_files(&p, ext, out);
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
}

#[test]
fn a_transcript_that_cannot_be_read_puts_its_path_and_cause_in_the_agent_row() {
    // stage 6 fix 4 (review item 5): the row stayed empty and idle with the cause on stderr only
    use std::os::unix::fs::PermissionsExt;
    let (f, _p, agents) = fixture("txerr");
    let mut txs = vec![];
    find_files(&f.home.join(".claude/projects"), "jsonl", &mut txs);
    txs.sort();
    // a main transcript (a subagent's file is read through another branch of the scan)
    let victim = txs.iter().find(|p| !p.to_string_lossy().contains("/subagents/")).expect("the fixture has a main transcript").clone();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&victim).is_ok() {
        return; // this process may read any file (root): nothing to show
    }
    let (rows, _) = agents.scan(&[], NOW);
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let with_err: Vec<&Value> = rows.iter().filter(|r| !r["error"].is_null()).collect();
    assert_eq!(with_err.len(), 1, "{rows:?}");
    let e = with_err[0]["error"].as_str().unwrap();
    assert!(e.contains(&victim.display().to_string()) && e.contains("Permission denied"), "{e}");
}

#[test]
fn a_sessions_folder_that_cannot_be_listed_is_a_row_naming_it() {
    // stage 6 fix 4 (review item 6): every agent of that home vanished with no row, no error and no log line
    use std::os::unix::fs::PermissionsExt;
    let (f, _p, agents) = fixture("sesserr");
    let sessions = f.home.join(".claude/sessions");
    assert!(sessions.is_dir(), "the fixture has a sessions folder");
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&sessions).is_ok() {
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o755)).unwrap();
        return; // this process may list any folder (root): nothing to show
    }
    let (rows, _) = agents.scan(&[], NOW);
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o755)).unwrap();
    let row = rows.iter().find(|r| !r["error"].is_null()).unwrap_or_else(|| panic!("no row names the folder: {rows:?}"));
    let e = row["error"].as_str().unwrap();
    assert!(e.contains(&sessions.display().to_string()) && e.contains("Permission denied"), "{e}");
    assert_eq!(row["status"], "error");
}

#[test]
fn the_notification_hook_marks_a_known_session_and_a_stray_one_is_unknown() {
    let (_f, _p, agents) = fixture("hook");
    agents.scan(&[], NOW);
    let sid = "22222222-2222-4222-8222-222222222222";
    assert!(agents.hook(&json!({"session_id": sid, "hook_event_name": "Notification", "message": "Claude needs your permission to use Bash"})));
    assert!(!agents.hook(&json!({"session_id": "00000000-0000-4000-8000-0000000000a1", "hook_event_name": "Notification", "message": "made up"})));
    assert!(!agents.hook(&json!({"hook_event_name": "Notification"})));
    // the idle prompt alert is not a need
    assert!(agents.hook(&json!({"session_id": sid, "hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "x"})));
    let (recs, _) = agents.scan(&[], NOW + 1.0);
    let r = recs.iter().find(|r| r["id"] == sid).unwrap();
    assert_eq!(r["needs_you"], true);
    assert_eq!(r["needs_plain"], "Wants to run a command — approve?");
    // Python queues every Notification it is sent, a stray session's too (as the answer of the route says `known_session: false`)
    assert_eq!(agents.take_needs().len(), 2);
    assert!(agents.take_needs().is_empty());
}

#[test]
fn a_screenshot_in_a_tool_result_is_kept_and_served() {
    let (_f, _p, agents) = fixture("shot");
    let (recs, _) = agents.scan(&[], NOW);
    let a = recs.iter().find(|r| r["id"].as_str() == Some("11111111-1111-4111-8111-111111111111")).unwrap();
    let id = a["shots"][0]["id"].as_str().unwrap();
    let (mt, bytes) = agents.shot("11111111-1111-4111-8111-111111111111", id).unwrap();
    assert_eq!((mt.as_str(), bytes.as_slice()), ("image/png", &b"hello world!"[..]));
    assert!(agents.shot("11111111-1111-4111-8111-111111111111", "0123456789abcdef").is_none());
    assert!(agents.shot("00000000-0000-4000-8000-0000000000a1", id).is_none());
}

#[test]
fn the_state_files_the_scan_writes_pass_the_state_checker() {
    // job-owners.json (a job under a --by name that is no session's), agents_gone.json (a session whose process ended),
    // agents_replaced.json (a session continued under a new id by /clear): written by the scan, read by compat/state/check_state.py
    let (mut f, _p, agents) = fixture("state");
    // the schema of agents_gone.json says `ctx_limit` is an integer (Python writes null when no window is set): give both models one
    std::fs::write(f.home.join(".claude/settings.json"), r#"{"modelSettings": {"claude-opus-5-5": {"autoCompactWindow": 200000}, "claude-sonnet-5-5": {"autoCompactWindow": 200000}}}"#).unwrap();
    let mut jobs: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/jobs.json")).unwrap()).unwrap();
    jobs[0]["by"] = json!("voxel3d");
    let (recs, _) = agents.scan(&jobs, NOW);
    assert_eq!(recs.len(), 2);
    let state = f.dir.join("state");
    assert!(state.join("job-owners.json").exists(), "the session that waits on the job was learned as its owner");
    // session 2 ends: it stays listed as idle and is kept in agents_gone.json
    let (b, rest): (Vec<Child>, Vec<Child>) = std::mem::take(&mut f.sleepers).into_iter().enumerate().partition_map_by_index(1);
    f.sleepers = rest;
    for mut c in b {
        c.kill().unwrap();
        c.wait().unwrap();
    }
    agents.scan(&jobs, NOW + 10.0);
    assert!(state.join("agents_gone.json").exists());
    // session 1 is cleared: its process goes on under a new session id (same host, folder and start time)
    let reg = f.home.join(".claude/sessions");
    let a_pid = f.sleepers[0].id();
    let old: Value = serde_json::from_str(&std::fs::read_to_string(reg.join(format!("{a_pid}.json"))).unwrap()).unwrap();
    let mut new = old.clone();
    new["sessionId"] = json!("33333333-3333-4333-8333-333333333333");
    std::fs::write(reg.join(format!("{a_pid}.json")), new.to_string()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20)); // a new modification time for the registry cache
    agents.scan(&jobs, NOW + 20.0);
    assert!(state.join("agents_replaced.json").exists(), "the old id was recorded as replaced");
    let replaced: Value = serde_json::from_str(&std::fs::read_to_string(state.join("agents_replaced.json")).unwrap()).unwrap();
    assert_eq!(replaced["11111111-1111-4111-8111-111111111111"], "33333333-3333-4333-8333-333333333333");
    // the status block is written in key order: a random order would give the same entries a new version at every build
    let block: std::collections::BTreeMap<String, String> = agents.replaced_map();
    assert_eq!(block["11111111-1111-4111-8111-111111111111"], "33333333-3333-4333-8333-333333333333");
    let o = Command::new("python3").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/state/check_state.py")).arg(&state).output().unwrap();
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_session_that_only_shares_folder_and_start_time_with_a_running_one_is_not_replaced() {
    // two processes started in the same folder in the same second: the one that ends is an ended session, not an earlier id of
    // the other one. Claude sessions and local agents alike
    for entrypoint in ["cli", "local-agent"] {
        let (mut f, _p, agents) = fixture(&format!("same_start_{entrypoint}"));
        let reg = f.home.join(".claude/sessions");
        let (a_pid, b_pid) = (f.sleepers[0].id(), f.sleepers[1].id());
        let read = |pid: u32| -> Value { serde_json::from_str(&std::fs::read_to_string(reg.join(format!("{pid}.json"))).unwrap()).unwrap() };
        let (mut a, mut b) = (read(a_pid), read(b_pid));
        b["cwd"] = a["cwd"].clone();
        b["startedAt"] = a["startedAt"].clone();
        a["entrypoint"] = json!(entrypoint);
        b["entrypoint"] = json!(entrypoint);
        std::fs::write(reg.join(format!("{a_pid}.json")), a.to_string()).unwrap();
        std::fs::write(reg.join(format!("{b_pid}.json")), b.to_string()).unwrap();
        let (recs, _) = agents.scan(&[], NOW);
        assert_eq!(recs.len(), 2);
        let mut gone = f.sleepers.remove(1);
        gone.kill().unwrap();
        gone.wait().unwrap();
        for at in [NOW + 10.0, NOW + 20.0] {
            let (recs, _) = agents.scan(&[], at);
            let r = recs.iter().find(|r| r["id"] == b["sessionId"]);
            assert!(r.is_some_and(|r| r["closed"] == true), "{entrypoint}: the ended session stays listed: {recs:?}");
        }
        assert!(agents.replaced_map().is_empty(), "{entrypoint}: {:?}", agents.replaced_map());
    }
}

trait PartitionByIndex: Iterator {
    /// Splits the items of an enumerated iterator: the one at `i` on one side, the others on the other.
    fn partition_map_by_index<T>(self, i: usize) -> (Vec<T>, Vec<T>)
    where
        Self: Iterator<Item = (usize, T)> + Sized,
    {
        let (mut one, mut rest) = (vec![], vec![]);
        for (k, x) in self {
            if k == i { one.push(x) } else { rest.push(x) }
        }
        (one, rest)
    }
}

impl<I: Iterator> PartitionByIndex for I {}

#[test]
fn who_reads_the_headings_and_builds_the_rows_as_python_does() {
    use job::agents::docs::headings;
    use job::agents::who::{line, parse_roster, rows};
    let (f, places, _agents) = fixture("who");
    let state = f.dir.join("state");
    std::fs::write(state.join("doc_track.json"), json!({"alpha": {"secs": {"Alpha": {"tt": NOW - 7200.0}, "Alpha › Alpha session": {"tt": NOW - 3600.0}}}}).to_string()).unwrap();
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/golden.json")).unwrap()).unwrap();
    let heads = headings(&places, &state);
    let got: Vec<Value> = heads.iter().map(|h| json!({"title": h.title, "sid": h.sid, "now": h.now, "t": h.t})).collect();
    let mut diffs = vec![];
    same("headings", &Value::Array(got), &golden["who"]["headings"], &mut diffs);
    let roster = parse_roster(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/roster.md")).unwrap());
    let live = vec![("Alpha session".to_string(), "11111111-1111-4111-8111-111111111111".to_string(), 1usize), ("beta".to_string(), "22222222-2222-4222-8222-222222222222".to_string(), 0usize)];
    // the golden was made with the registry's live sessions (not the "gone" ones): the two fixture sessions
    let r = rows(&roster, &heads, &live, NOW + 3.0);
    let text = serde_json::to_string(&r).unwrap().replace(&f.home.to_string_lossy().to_string(), "@HOME@");
    same("rows", &serde_json::from_str::<Value>(&text).unwrap(), &golden["who"]["rows"], &mut diffs);
    let lines: Vec<String> = r.iter().map(|x| line(x, NOW + 3.0)).collect();
    assert_eq!(serde_json::to_value(lines).unwrap(), golden["who"]["lines"]);
    assert!(diffs.is_empty(), "{} differences from Python:\n{}", diffs.len(), diffs.join("\n"));
}

/// Append the two records Claude Code writes on a rename to a transcript.
fn rename(transcript: &Path, sid: &str, title: &str) {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(transcript).unwrap();
    writeln!(f, r#"{{"type":"custom-title","customTitle":"{title}","sessionId":"{sid}"}}"#).unwrap();
    writeln!(f, r#"{{"type":"agent-name","agentName":"{title}","sessionId":"{sid}"}}"#).unwrap();
}

fn name_in(rows: &[Value], sid: &str) -> String {
    rows.iter().find(|r| r["id"] == sid).unwrap_or_else(|| panic!("no row {sid}: {rows:?}"))["name"].as_str().unwrap().to_string()
}

const A: &str = "11111111-1111-4111-8111-111111111111";

fn transcript_of(f: &Fixture, sid: &str) -> std::path::PathBuf {
    let mut all = vec![];
    find_files(&f.home.join(".claude/projects"), "jsonl", &mut all);
    all.into_iter().find(|p| p.file_stem().is_some_and(|s| s == sid)).expect("the fixture has the transcript")
}

/// The desktop app's session file for `sid`, holding `title`.
fn desk_file(root: &Path, sid: &str, title: &str) {
    let d = root.join("u/w");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(format!("local_{sid}.json")), json!({"cliSessionId": sid, "title": title, "titleSource": "auto", "cwd": "/x/alpha", "createdAt": 1797400000000u64, "lastActivityAt": 1797401000000u64}).to_string()).unwrap();
}

/// `fixture` with a desktop-app sessions folder.
fn fixture_with_desk(name: &str) -> (Fixture, Agents, std::path::PathBuf) {
    let (f, places, first) = fixture(name);
    drop(first); // it holds the places too
    let mut places = Arc::into_inner(places).expect("the fixture's own scan is dropped");
    let root = f.dir.join("desk");
    places.desktop_sessions = Some(root.clone());
    let agents = Agents::new(Arc::new(places), State::new(f.dir.join("state")));
    (f, agents, root)
}

#[test]
fn a_rename_shows_in_the_agents_list_at_the_next_poll() {
    let (f, _p, agents) = fixture("rename");
    let t = transcript_of(&f, A);
    rename(&t, A, "Harbour keeper");
    assert_eq!(name_in(&agents.scan(&[], NOW).0, A), "Harbour keeper");
    rename(&t, A, "Harbour keeper (retired 25 Dec)");
    assert_eq!(name_in(&agents.scan(&[], NOW + 10.0).0, A), "Harbour keeper (retired 25 Dec)");
}

#[test]
fn the_transcripts_title_wins_over_the_desktop_apps_stale_one() {
    // 25 Dec 2026: renamed from a second process, the desktop app's file kept the old title, and the list showed it
    let (mut f, agents, desk) = fixture_with_desk("renamedesk");
    desk_file(&desk, A, "Harbour keeper");
    rename(&transcript_of(&f, A), A, "Harbour keeper (retired 25 Dec)");
    assert_eq!(name_in(&agents.scan(&[], NOW).0, A), "Harbour keeper (retired 25 Dec)", "live");
    let mut s = f.sleepers.remove(0);
    s.kill().unwrap();
    s.wait().unwrap();
    assert_eq!(name_in(&agents.scan(&[], NOW + 10.0).0, A), "Harbour keeper (retired 25 Dec)", "its process ended");
    rename(&transcript_of(&f, A), A, "Harbour keeper (retired 26 Dec)");
    assert_eq!(name_in(&agents.scan(&[], NOW + 20.0).0, A), "Harbour keeper (retired 26 Dec)", "renamed after it ended");
}

#[test]
fn a_session_only_the_desktop_app_lists_takes_its_transcripts_title() {
    let (f, agents, desk) = fixture_with_desk("renameonlydesk");
    let sid = "44444444-4444-4444-8444-444444444444";
    desk_file(&desk, sid, "Net mender");
    let t = transcript_of(&f, A).with_file_name(format!("{sid}.jsonl"));
    rename(&t, sid, "Net mender (retired 25 Dec)");
    assert_eq!(name_in(&agents.scan(&[], NOW).0, sid), "Net mender (retired 25 Dec)");
}

// ---- which project a session sits under (made-up projects `walnut` and `pecan`)

/// The fixture's session A, renamed, started in `cwd` (below the home) with `tools` as its whole transcript.
fn placed(name: &str, cwd: &str, tools: &[(&str, Value)]) -> (Fixture, Agents) {
    let (f, _p, agents) = fixture(name);
    for p in ["walnut", "pecan"] {
        std::fs::create_dir_all(f.home.join("Code").join(p)).unwrap();
    }
    let reg = f.home.join(".claude/sessions").join(format!("{}.json", f.sleepers[0].id()));
    let mut d: Value = serde_json::from_str(&std::fs::read_to_string(&reg).unwrap()).unwrap();
    assert_eq!(d["sessionId"], A);
    let cwd = f.home.join(cwd);
    std::fs::create_dir_all(&cwd).unwrap();
    d["cwd"] = json!(cwd.display().to_string());
    d["name"] = json!("Nut counter");
    std::fs::write(&reg, d.to_string()).unwrap();
    std::fs::remove_file(f.home.join("Code/alpha/correspondence.md")).unwrap();
    let t = transcript_of(&f, A);
    std::fs::remove_dir_all(t.with_extension("")).unwrap(); // its subagents
    std::fs::write(&t, "").unwrap();
    use_tools(&f, 0, tools);
    (f, agents)
}

/// Appends one tool call each to session A's transcript; `@HOME@` in an input is the fixture's home. `from` numbers the calls.
fn use_tools(f: &Fixture, from: usize, tools: &[(&str, Value)]) {
    use std::io::Write;
    let mut out = std::fs::OpenOptions::new().append(true).open(transcript_of(f, A)).unwrap();
    for (i, (tool, input)) in tools.iter().enumerate() {
        let n = from + i;
        // `parentUuid` first, as Claude Code writes: a line that starts with `type` is read only if it is a queued message
        let line = json!({"parentUuid": "p", "type": "assistant", "uuid": format!("u{n}"), "timestamp": "2026-12-16T06:04:50.000Z", "requestId": format!("r{n}"),
            "message": {"model": "claude-sonnet-5-5", "id": format!("m{n}"), "role": "assistant", "content": [{"type": "tool_use", "id": format!("tu{n}"), "name": tool, "input": input}],
                "usage": {"input_tokens": 1}}});
        writeln!(out, "{}", line.to_string().replace("@HOME@", &f.home.display().to_string())).unwrap();
    }
}

fn reads_of_pecan() -> Vec<(&'static str, Value)> {
    vec![
        ("Bash", json!({"command": "cat @HOME@/Code/pecan/notes.txt"})),
        ("Read", json!({"file_path": "@HOME@/Code/pecan/fit.py"})),
        ("Grep", json!({"pattern": "x", "path": "@HOME@/Code/pecan"})),
    ]
}

fn edit_of(project: &str) -> (&'static str, Value) {
    ("Edit", json!({"file_path": format!("@HOME@/Code/{project}/fit.py"), "old_string": "a", "new_string": "b"}))
}

fn label_at(agents: &Agents, t: f64) -> Value {
    agents.scan(&[], t).0.into_iter().find(|r| r["id"] == A).expect("session A is listed")["project_label"].clone()
}

fn heading(f: &Fixture, project: &str) {
    std::fs::write(f.home.join("Code").join(project).join("correspondence.md"), format!("# P\n\n## Some other title\n<!-- session: {A} -->\nNow: counting.\n")).unwrap();
}

fn roster(f: &Fixture, project: &str) {
    std::fs::write(f.home.join(".claude/roster.md"), format!("| Session title | Responsible for | Message when |\n|---|---|---|\n| Nut counter (WSL) | The nut count in `{project}` and its `plot`. | never |\n")).unwrap();
}

#[test]
fn a_session_started_in_a_project_stays_there_when_it_reads_another() {
    let (_f, agents) = placed("p_reads", "Code/walnut", &reads_of_pecan());
    assert_eq!(label_at(&agents, NOW), "Walnut");
}

#[test]
fn a_heading_with_the_session_id_places_a_session_with_no_job() {
    let (f, agents) = placed("p_heading", "Code", &[]);
    heading(&f, "walnut");
    assert_eq!(label_at(&agents, NOW), "Walnut");
}

#[test]
fn a_roster_row_places_a_session_with_no_job() {
    let (f, agents) = placed("p_roster", "Code", &reads_of_pecan());
    roster(&f, "walnut");
    assert_eq!(label_at(&agents, NOW), "Walnut");
}

#[test]
fn the_heading_comes_before_the_roster_row_and_the_row_before_the_start_folder() {
    let (f, agents) = placed("p_order", "Code/pecan", &[edit_of("pecan")]);
    roster(&f, "walnut");
    assert_eq!(label_at(&agents, NOW), "Walnut", "roster over start folder");
    let (f, agents) = placed("p_order2", "Code/pecan", &[edit_of("pecan")]);
    heading(&f, "walnut");
    roster(&f, "pecan");
    assert_eq!(label_at(&agents, NOW), "Walnut", "heading over roster");
}

#[test]
fn a_path_that_was_only_read_places_no_session() {
    let (_f, agents) = placed("p_onlyread", "Code", &reads_of_pecan());
    assert_eq!(label_at(&agents, NOW), Value::Null);
}

#[test]
fn a_session_started_at_the_parent_folder_sits_under_the_project_it_edits() {
    let mut tools = reads_of_pecan();
    tools.push(edit_of("walnut"));
    let (_f, agents) = placed("p_edits", "Code", &tools);
    assert_eq!(label_at(&agents, NOW), "Walnut");
}

#[test]
fn a_session_started_in_a_worktree_sits_under_the_main_project() {
    let (f, agents) = placed("p_worktree", "Code/.worktrees/walnut/w1", &[]);
    let gitdir = format!("gitdir: {}/Code/walnut/.git/worktrees/w1\n", f.home.display());
    std::fs::write(f.home.join("Code/.worktrees/walnut/w1/.git"), gitdir).unwrap();
    assert_eq!(label_at(&agents, NOW), "Walnut");
}

#[test]
fn a_sessions_project_does_not_change_between_two_polls_when_it_only_reads() {
    let (f, agents) = placed("p_polls", "Code", &[edit_of("walnut")]);
    assert_eq!(label_at(&agents, NOW), "Walnut");
    use_tools(&f, 1, &reads_of_pecan());
    assert_eq!(label_at(&agents, NOW + 10.0), "Walnut", "after reading another project");
    assert_eq!(label_at(&agents, NOW + 7200.0), "Walnut", "two hours later");
}

#[test]
fn an_idle_sessions_record_keeps_its_version_as_its_events_age_out() {
    // 28 Dec 2026: `projects[].n` fell as events left the 30 minute window, so the changed-sessions poll resent idle sessions
    let (f, places, agents) = fixture("still");
    let id = "22222222-2222-4222-8222-222222222222"; // idle; its two tool calls are at 06:04:50 and 06:05:20
    let mut txs = vec![];
    find_files(&f.home.join(".claude/projects"), "jsonl", &mut txs);
    let tx = txs.into_iter().find(|p| p.to_string_lossy().contains(id)).expect("the session's transcript");
    // its edit once more at 06:06:30, so that each project keeps an event while the older ones leave
    let mut text = std::fs::read_to_string(&tx).unwrap();
    let edit = text.lines().find(|l| l.contains("\"btu1\"") && l.contains("tool_use\"") && l.contains("\"b2\"")).expect("the edit line").to_string();
    let again = edit.replace("\"b2\"", "\"b6\"").replace("btu1", "btu3").replace("bm1", "bm3").replace("breq1", "breq3").replace("06:04:50", "06:06:30");
    text.push_str(&again);
    text.push('\n');
    std::fs::write(&tx, text).unwrap();
    let at = |now: f64| agents.scan(&[], now).0.into_iter().find(|r| r["id"] == id).expect("the session is listed");
    let ver = |r: &Value| job::agents::status::list_vers(std::slice::from_ref(r)).list;
    // NOW is 06:20:00: at NOW + 910 the 06:04:50 edit is over 30 minutes old, at NOW + 970 the 06:05:20 read is too
    let (a, b) = (at(NOW + 910.0), at(NOW + 970.0));
    assert_ne!(a["projects"], b["projects"], "an event must have aged out, or this shows nothing");
    assert_eq!(ver(&a), ver(&b), "{a}\n{b}");
    // a new event still changes the version. A fresh scan each side (an idle session's file is looked at only every 10 s of real
    // time), both fresh, so that only the event differs between them
    let fresh = || {
        let a = Agents::new(places.clone(), State::new(f.dir.join("state")));
        a.scan(&[], NOW + 970.0).0.into_iter().find(|r| r["id"] == id).expect("the session is listed")
    };
    let before = fresh();
    assert_eq!(ver(&before), ver(&fresh()), "two fresh scans of one file differ");
    let mut text = std::fs::read_to_string(&tx).unwrap();
    text.push_str(&again.replace("\"b6\"", "\"b7\"").replace("btu3", "btu4").replace("bm3", "bm4").replace("breq3", "breq4").replace("06:06:30", "06:07:00"));
    text.push('\n');
    std::fs::write(&tx, text).unwrap();
    assert_ne!(ver(&before), ver(&fresh()));
}
