//! The 2-hour review gate: `job run` with `--eta` over 2 h starts only on a review of this run, read from the reviewing
//! agent's own transcript. The transcripts here are synthetic, shaped like Claude Code's subagent files.

mod common;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

static SEQ: AtomicU32 = AtomicU32::new(0);
/// The session that submits; its subagents are the reviewers.
const SESSION: &str = "11111111-2222-3333-4444-555555555555";
/// The script's time (2023-11-14T22:13:20Z) lies before the review of `T_REVIEW`.
const T_SCRIPT: u64 = 1_700_000_000;
const T_REVIEW: &str = "2023-11-15T10:00:00.000Z";

struct Fx {
    dir: PathBuf,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("review_gate").join(format!("{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["state", "home", "code/proj/plan"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let tree = [
            r#"{"id":"root","parent":null,"state":"open","short":"Does it work?","title":"Root","result":"Not yet"}"#,
            r#"{"id":"arms","parent":"root","state":"open","short":"Do the arms differ?","title":"Arms","result":"Not yet"}"#,
            r#"{"id":"scan","parent":"root","state":"open","short":"Is the scan flat?","title":"Scan","result":"Not yet"}"#,
        ];
        std::fs::write(dir.join("code/proj/plan/tree.jsonl"), tree.join("\n") + "\n").unwrap();
        let fx = Fx { dir };
        fx.script("arms.py", T_SCRIPT);
        fx.script("scan.py", T_SCRIPT);
        fx
    }

    fn work(&self) -> PathBuf {
        self.dir.join("code/proj")
    }

    fn script(&self, name: &str, mtime: u64) {
        let p = self.work().join(name);
        std::fs::write(&p, "print(1)\n").unwrap();
        self.touch(name, mtime);
    }

    fn touch(&self, name: &str, mtime: u64) {
        let f = std::fs::File::options().write(true).open(self.work().join(name)).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(mtime)).unwrap();
    }

    /// A subagent's transcript: its brief, the tool calls in `calls`, and its report handed back (`None`: still working).
    fn agent(&self, id: &str, brief: &str, calls: &[(&str, Value)], report: Option<&str>) {
        let d = self.dir.join("home/.claude/projects/-home-x-code").join(SESSION).join("subagents");
        std::fs::create_dir_all(&d).unwrap();
        let line = |ty: &str, message: Value| json!({"type": ty, "isSidechain": true, "agentId": id, "sessionId": SESSION, "timestamp": T_REVIEW, "message": message}).to_string();
        let mut lines = vec![
            json!({"type": "attachment", "agentId": id, "timestamp": T_REVIEW, "attachment": {"type": "queued_command"}}).to_string(),
            line("user", json!({"role": "user", "content": brief})),
        ];
        for (i, (name, input)) in calls.iter().enumerate() {
            lines.push(line("assistant", json!({"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": format!("t{i}"), "name": name, "input": input}]})));
            lines.push(line("user", json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t{i}"), "content": "ok"}]})));
        }
        if let Some(r) = report {
            lines.push(line("assistant", json!({"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "h", "name": "SubagentHandback", "input": {"message": r}}]})));
            lines.push(line("user", json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "h", "content": "Report delivered"}]})));
        }
        std::fs::write(d.join(format!("agent-{id}.jsonl")), lines.join("\n") + "\n").unwrap();
        std::fs::write(d.join(format!("agent-{id}.meta.json")), r#"{"agentType":"reviewer"}"#).unwrap();
    }

    fn job(&self, args: &[&str]) -> Output {
        let mut c = common::job(&self.dir);
        c.args(args)
            .current_dir(self.work())
            .env("HOME", self.dir.join("home"))
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_PROJECT_ROOTS", self.dir.join("code"))
            .env("JOBRS_TEST_UNITS", "1")
            .env("CLAUDE_CODE_SESSION_ID", SESSION)
            .env("JOB_BY", "gate-test");
        c.output().expect("run job")
    }

    /// A held run of `cmd` for step `step`: registration only, nothing starts.
    fn hold(&self, step: &str, eta: &str, review: Option<&str>, cmd: &[&str]) -> Output {
        let mut a = vec!["run", "--hold", "--why", "gate test", "--step", step, "--eta", eta, "--mem", "1G", "--out", "out", "--disk", "1G"];
        if let Some(r) = review {
            a.extend(["--review", r]);
        }
        a.push("--");
        a.extend_from_slice(cmd);
        self.job(&a)
    }

    fn record(&self, o: &Output) -> Value {
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        let id = text(&o.stdout).split_whitespace().next().expect("an id").to_string();
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state/jobs").join(format!("{id}.json"))).unwrap()).unwrap()
    }
}

fn refused(o: &Output, words: &str) {
    let err = text(&o.stderr);
    assert!(!o.status.success(), "accepted: {}{err}", text(&o.stdout));
    assert!(err.contains(words), "no `{words}` in: {err}");
}

const BRIEF: &str = "Review the run of step arms before it starts: the script arms.py. Is it like for like?";

#[test]
fn a_review_file_written_for_another_run_is_refused() {
    // the real case: one review file, written for two arms of one study, passed 81 jobs under other steps and scripts
    let f = Fx::new("file");
    std::fs::write(f.work().join("review.md"), "Review of step arms, script arms.py: fine.\n").unwrap();
    refused(&f.hold("scan", "3h", Some("review.md"), &["python3", "scan.py"]), "takes the id of the reviewing agent");
}

#[test]
fn a_review_whose_brief_names_another_step_or_script_is_refused() {
    let f = Fx::new("brief");
    f.agent("rev1", BRIEF, &[], Some("Fine."));
    refused(&f.hold("scan", "3h", Some("rev1"), &["python3", "scan.py"]), "does not name step scan");
    refused(&f.hold("arms", "3h", Some("rev1"), &["python3", "scan.py"]), "does not name the script scan.py");
    // a longer word that holds the step id or the file name is not the name
    f.agent("rev2", "Review step arms-2 and myarms.py", &[], Some("Fine."));
    refused(&f.hold("arms", "3h", Some("rev2"), &["python3", "arms.py"]), "does not name step arms");
    refused(&f.hold("none", "3h", Some("rev2"), &["python3", "arms.py"]), "does not name the script arms.py");
    // --step none: the script alone
    f.agent("rev3", "Review arms.py.", &[], Some("Fine."));
    assert!(f.hold("none", "3h", Some("rev3"), &["env", "A=1", "nice", "python3", "-u", "arms.py"]).status.success());
}

#[test]
fn the_submitters_own_review_is_refused() {
    let f = Fx::new("own");
    refused(&f.hold("arms", "3h", Some(SESSION), &["python3", "arms.py"]), "your own");
    let script = f.work().join("arms.py").display().to_string();
    f.agent("builder", BRIEF, &[("Edit", json!({"file_path": script}))], Some("The run is like-for-like."));
    refused(&f.hold("arms", "3h", Some("builder"), &["python3", "arms.py"]), "wrote or edited");
    refused(&f.hold("arms", "3h", Some("nobody"), &["python3", "arms.py"]), "no transcript");
    // a subagent that names itself while it works has no report yet
    f.agent("working", BRIEF, &[("Bash", json!({"command": "job run ..."}))], None);
    refused(&f.hold("arms", "3h", Some("working"), &["python3", "arms.py"]), "has not ended");
    f.agent("rev", BRIEF, &[], Some("Fine."));
    refused(&f.hold("arms", "3h", Some("rev"), &["bash", "-c", "python3 arms.py"]), "name the script as a file");
}

#[test]
fn a_script_changed_after_the_review_is_refused_and_an_unchanged_one_accepted_with_the_report() {
    let f = Fx::new("changed");
    let report = "Fix first: the link will drop.\n\n1. `arms.py` line 3 \"retries\" nothing.\n";
    f.agent("rev", BRIEF, &[("Read", json!({"file_path": f.work().join("arms.py").display().to_string()}))], Some(report));
    let rec = f.record(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]));
    assert_eq!(rec["review"]["report"].as_str(), Some(report));
    assert_eq!(rec["review"]["agent"].as_str(), Some("rev"));
    assert_eq!(rec["review"]["script"].as_str(), Some(f.work().canonicalize().unwrap().join("arms.py").display().to_string().as_str()));
    assert_eq!(rec["review"]["script_time"].as_f64(), Some(T_SCRIPT as f64));
    // 2023-11-15T10:00:00Z
    assert_eq!(rec["review"]["ended"].as_f64(), Some(1_700_042_400.0));

    // a held job whose script changes before it starts does not start
    f.touch("arms.py", 1_800_000_000);
    let id = rec["id"].as_str().unwrap();
    let o = f.job(&["start", id]);
    assert!(!o.status.success(), "{}", text(&o.stdout));
    assert!(format!("{}{}", text(&o.stdout), text(&o.stderr)).contains("changed after its review"), "{}", text(&o.stderr));
    refused(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]), "changed after the review");
}

#[test]
fn a_run_of_two_hours_needs_no_review() {
    let f = Fx::new("short");
    assert!(f.record(&f.hold("arms", "2h", None, &["bash", "-c", "true"])).get("review").is_none());
    refused(&f.hold("arms", "2h1m", None, &["python3", "arms.py"]), "--review AGENT_ID");
}
