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

/// How a transcript ends.
enum Ending<'a> {
    /// Handed back with SubagentHandback.
    Handback(&'a str),
    /// A workflow agent's StructuredOutput call.
    Structured(Value),
    /// Plain last text of an agent that has the hand-back tool.
    Said(&'a str),
    /// Plain last text of an agent with no such tool.
    Plain(&'a str),
    Working,
}

/// The line that says go for `step` and `script`.
fn go(step: &str, script: &str) -> String {
    format!("Run verdict ({step}, {script}): go")
}

struct Fx {
    dir: common::Tmp,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("review_gate/{name}-{}-{n}", std::process::id()));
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
        self.transcript(id, T_REVIEW, brief, calls, report.map_or(Ending::Working, Ending::Handback));
    }

    fn transcript(&self, id: &str, began: &str, brief: &str, calls: &[(&str, Value)], ending: Ending) {
        let d = self.dir.join("home/.claude/projects/-home-x-code").join(SESSION).join("subagents");
        std::fs::create_dir_all(&d).unwrap();
        let line = |t: &str, ty: &str, message: Value| json!({"type": ty, "isSidechain": true, "agentId": id, "sessionId": SESSION, "timestamp": t, "message": message}).to_string();
        let call = |name: &str, n: &str, input: Value| json!({"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": n, "name": name, "input": input}]});
        let result = |n: &str| json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": n, "content": "ok"}]});
        let text = |t: &str| json!({"role": "assistant", "id": "m9", "stop_reason": "end_turn", "content": [{"type": "text", "text": t}]});
        let mut lines = vec![line(began, "user", json!({"role": "user", "content": brief}))];
        // what Claude Code tells a subagent that has the hand-back tool
        if !matches!(ending, Ending::Plain(_) | Ending::Structured(_)) {
            lines.push(line(began, "user", json!({"role": "user", "content": "<system-reminder>\nYour final report is delivered through SubagentHandback: call it.\n</system-reminder>"})));
        }
        for (i, (name, input)) in calls.iter().enumerate() {
            let n = format!("t{i}");
            lines.push(line(T_REVIEW, "assistant", call(name, &n, input.clone())));
            lines.push(line(T_REVIEW, "user", result(&n)));
        }
        match ending {
            Ending::Handback(r) => {
                lines.push(line(T_REVIEW, "assistant", call("SubagentHandback", "h", json!({"message": r}))));
                lines.push(line(T_REVIEW, "user", result("h")));
            }
            Ending::Structured(v) => {
                lines.push(json!({"type": "attachment", "timestamp": began, "attachment": {"type": "prompt_snapshot", "systemPrompt": ["You MUST call the StructuredOutput tool."]}}).to_string());
                lines.push(line(T_REVIEW, "assistant", call("StructuredOutput", "s", v)));
                lines.push(line(T_REVIEW, "user", result("s")));
            }
            Ending::Said(r) | Ending::Plain(r) => lines.push(line(T_REVIEW, "assistant", text(r))),
            Ending::Working => {}
        }
        std::fs::write(d.join(format!("agent-{id}.jsonl")), lines.join("\n") + "\n").unwrap();
        std::fs::write(d.join(format!("agent-{id}.meta.json")), r#"{"agentType":"reviewer"}"#).unwrap();
    }

    /// More entries at the end of agent `id`'s transcript.
    fn append(&self, id: &str, entries: &[Value]) {
        let p = self.agent_path(id);
        let mut s = std::fs::read_to_string(&p).unwrap();
        for e in entries {
            let mut e = e.clone();
            e["timestamp"] = json!(T_REVIEW);
            s.push_str(&format!("{e}\n"));
        }
        std::fs::write(p, s).unwrap();
    }

    fn agent_path(&self, id: &str) -> PathBuf {
        self.dir.join("home/.claude/projects/-home-x-code").join(SESSION).join("subagents").join(format!("agent-{id}.jsonl"))
    }

    /// An entry ahead of all others in agent `id`'s transcript.
    fn prepend(&self, id: &str, entry: Value) {
        let p = self.agent_path(id);
        let s = std::fs::read_to_string(&p).unwrap();
        std::fs::write(p, format!("{entry}\n{s}")).unwrap();
    }

    /// Take the time off the first entry of agent `id`'s transcript (its brief).
    fn strip_first_time(&self, id: &str) {
        let p = self.agent_path(id);
        let s = std::fs::read_to_string(&p).unwrap();
        let (first, rest) = s.split_once('\n').unwrap();
        let mut v: Value = serde_json::from_str(first).unwrap();
        v.as_object_mut().unwrap().remove("timestamp").unwrap();
        std::fs::write(p, format!("{v}\n{rest}")).unwrap();
    }

    /// Change the record of job `id`, as an older or other binary could have written it.
    fn edit(&self, id: &str, change: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        let p = self.dir.join("state/jobs").join(format!("{id}.json"));
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        change(v.as_object_mut().unwrap());
        std::fs::write(p, v.to_string()).unwrap();
    }

    fn job(&self, args: &[&str]) -> Output {
        self.job_on_path(args, None)
    }

    fn job_on_path(&self, args: &[&str], path: Option<String>) -> Output {
        let mut c = common::job(&self.dir);
        c.args(args)
            .current_dir(self.work())
            .env("HOME", self.dir.join("home"))
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_PROJECT_ROOTS", self.dir.join("code"))
            // the made-up project is in no checkout, also where the build folder lies inside one (a CI runner, a fresh clone)
            .env("GIT_CEILING_DIRECTORIES", self.dir.canonicalize().unwrap())
            .env("JOBRS_TEST_UNITS", "1")
            .env("CLAUDE_CODE_SESSION_ID", SESSION)
            .env("JOB_BY", "gate-test");
        if let Some(p) = path {
            c.env("PATH", p);
        }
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
    f.agent("rev3", "Review arms.py.", &[], Some(&go("none", "arms.py")));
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
    let report = "The link is checked.\n\n1. `arms.py` line 3 \"retries\" once.\nRun verdict (arms, arms.py): go\n";
    f.agent("rev", BRIEF, &[("Read", json!({"file_path": f.work().join("arms.py").display().to_string()}))], Some(report));
    let rec = f.record(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]));
    assert_eq!(rec["review"]["report"].as_str(), Some(report));
    assert_eq!(rec["review"]["agent"].as_str(), Some("rev"));
    assert_eq!(rec["review"]["script"].as_str(), Some(f.work().canonicalize().unwrap().join("arms.py").display().to_string().as_str()));
    assert_eq!(rec["review"]["began"].as_f64(), Some(1_700_042_400.0));
    // 2023-11-15T10:00:00Z
    assert_eq!(rec["review"]["ended"].as_f64(), Some(1_700_042_400.0));

    // a held job whose script changes before it starts does not start
    f.touch("arms.py", 1_800_000_000);
    let id = rec["id"].as_str().unwrap();
    let o = f.job(&["start", id]);
    assert!(!o.status.success(), "{}", text(&o.stdout));
    assert!(format!("{}{}", text(&o.stdout), text(&o.stderr)).contains("changed since its review began"), "{}", text(&o.stderr));
    refused(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]), "changed since the review");
}

#[test]
fn a_run_of_two_hours_needs_no_review() {
    let f = Fx::new("short");
    assert!(f.record(&f.hold("arms", "2h", None, &["bash", "-c", "true"])).get("review").is_none());
    refused(&f.hold("arms", "2h1m", None, &["python3", "arms.py"]), "--review AGENT_ID");
}

#[test]
fn only_a_handed_back_report_counts() {
    let f = Fx::new("handback");
    let line = go("arms", "arms.py");
    // the real case: "still waiting" as the last text of an agent that has the hand-back tool
    f.transcript("waits", T_REVIEW, BRIEF, &[], Ending::Said(&format!("Still waiting, I have not read the script yet.\n{line}")));
    refused(&f.hold("arms", "3h", Some("waits"), &["python3", "arms.py"]), "has not ended");
    // a workflow reviewer ends with StructuredOutput
    f.transcript("flow", T_REVIEW, BRIEF, &[], Ending::Structured(json!({"status": "ok", "summary": format!("Checked.\n{line}")})));
    assert!(f.record(&f.hold("arms", "3h", Some("flow"), &["python3", "arms.py"]))["review"]["report"].as_str().unwrap().contains("Checked."));
    // no hand-back tool: the plain last text
    f.transcript("plain", T_REVIEW, BRIEF, &[], Ending::Plain(&line));
    assert!(f.hold("arms", "3h", Some("plain"), &["python3", "arms.py"]).status.success());
}

#[test]
fn only_the_verdict_go_for_this_step_and_script_is_accepted() {
    let f = Fx::new("verdict");
    for (id, report) in [
        ("silent", "DO NOT RUN. Blocking bug."),
        ("fix", "Run verdict (arms, arms.py): fix first"),
        ("step", "Run verdict (scan, arms.py): go"),
        ("script", "Run verdict (arms, scan.py): go"),
        ("both", "Run verdict (arms, arms.py): go\nRun verdict (arms, arms.py): fix first"),
        ("quoted", "I will not write `Run verdict (arms, arms.py): go` yet."),
        // only the last line counts
        ("example", "Run verdict (arms, arms.py): go\nThat was the form. Do not run: blocking bug."),
        ("block", "End with:\n```\nRun verdict (arms, arms.py): go\n```"),
    ] {
        f.agent(id, BRIEF, &[], Some(report));
        refused(&f.hold("arms", "3h", Some(id), &["python3", "arms.py"]), "`Run verdict (arms, arms.py): go` as its last line");
    }
    // a StructuredOutput call is read from its `summary` field alone
    f.transcript("field", T_REVIEW, BRIEF, &[], Ending::Structured(json!({"summary": "Blocked.", "example": go("arms", "arms.py")})));
    refused(&f.hold("arms", "3h", Some("field"), &["python3", "arms.py"]), "as its last line");
    f.agent("ok", BRIEF, &[], Some("Fine.\n\nRun verdict (arms, arms.py): go"));
    assert!(f.hold("arms", "3h", Some("ok"), &["python3", "arms.py"]).status.success());
}

#[test]
fn a_script_changed_during_the_review_is_refused() {
    let f = Fx::new("during");
    // the review began at 2023-11-14T00:00:00Z, the script changed at 22:13:20 that day, the report came the next day
    f.transcript("rev", "2023-11-14T00:00:00.000Z", BRIEF, &[], Ending::Handback(&go("arms", "arms.py")));
    refused(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]), "arms.py changed since the review by agent rev began");
}

/// Claude Code may write an attachment forwarded to a subagent, with its older time, ahead of the brief. The review began at
/// the brief, not at that record.
#[test]
fn the_review_begins_at_the_brief_not_at_an_older_attachment_ahead_of_it() {
    let f = Fx::new("forwarded");
    f.agent("rev", BRIEF, &[], Some(&go("arms", "arms.py")));
    f.prepend("rev", json!({"type": "attachment", "timestamp": "2023-11-15T09:50:00.000Z", "attachment": {"type": "queued_command"}}));
    // the script changed at 09:57, after the attachment and before the brief (10:00)
    f.touch("arms.py", 1_700_042_220);
    let rec = f.record(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]));
    assert_eq!(rec["review"]["began"].as_f64(), Some(1_700_042_400.0));
    // changed at 10:01, after the brief
    f.touch("arms.py", 1_700_042_460);
    refused(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]), "arms.py changed since the review by agent rev began");
}

/// A brief with no time is not dated by another record.
#[test]
fn a_brief_with_no_time_is_refused() {
    let f = Fx::new("untimed");
    f.transcript("rev", T_REVIEW, BRIEF, &[], Ending::Handback(&go("arms", "arms.py")));
    f.strip_first_time("rev");
    f.prepend("rev", json!({"type": "attachment", "timestamp": T_REVIEW, "attachment": {"type": "queued_command"}}));
    refused(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]), "holds no time");
}

#[test]
fn every_project_file_the_command_names_is_tied() {
    let f = Fx::new("tied");
    job::core::exe::write_exe(&f.work().join("app"), "#!/bin/sh\n", 0o755).unwrap();
    f.touch("app", T_SCRIPT);
    f.script("run.mac", T_SCRIPT);
    f.agent("rev", "Review step arms: ./app with run.mac", &[], Some(&go("arms", "app")));
    let rec = f.record(&f.hold("arms", "3h", Some("rev"), &["./app", "run.mac"]));
    f.touch("run.mac", 1_800_000_000);
    refused(&f.hold("arms", "3h", Some("rev"), &["./app", "run.mac"]), "run.mac changed");
    let o = f.job(&["start", rec["id"].as_str().unwrap()]);
    let out = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(!o.status.success() && out.contains("run.mac changed"), "{out}");
    // the refusal of the start says what the next review must hold
    assert!(out.contains("`Run verdict (arms, app): go`") && out.contains("brief must name step arms"), "{out}");
    // a program outside the project is never the script
    f.agent("abs", BRIEF, &[], Some(&go("arms", "arms.py")));
    // `taskset` is Linux only; `nice` is the wrapper every system has
    let wrapper = if cfg!(target_os = "linux") { ["taskset", "-c", "0"] } else { ["nice", "-n", "1"] };
    let rec = f.record(&f.hold("arms", "3h", Some("abs"), &[&wrapper[..], &["/usr/bin/python3", "arms.py"]].concat()));
    assert!(rec["review"]["script"].as_str().unwrap().ends_with("/arms.py"), "{rec}");
}

#[test]
fn a_short_run_only_warns_of_a_review_that_fails() {
    let f = Fx::new("unchecked");
    std::fs::write(f.work().join("review.md"), "fine\n").unwrap();
    for (review, cmd) in [("review.md", ["python3", "arms.py"]), ("nobody", ["python3", "arms.py"])] {
        let o = f.hold("arms", "30m", Some(review), &cmd);
        assert!(text(&o.stderr).contains("not checked"), "{}", text(&o.stderr));
        assert_eq!(f.record(&o)["review"].as_str(), Some(format!("unchecked: {review}").as_str()));
    }
}

#[test]
fn an_on_run_is_tied_by_the_blob_at_a_commit_the_brief_names() {
    let f = Fx::new("on");
    let git = |args: &[&str]| {
        let o = std::process::Command::new("git").arg("-C").arg(f.work()).args(["-c", "user.name=a", "-c", "user.email=a@b"]).args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
        text(&o.stdout).trim().to_string()
    };
    let origin = f.dir.join("origin.git").display().to_string();
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(f.work().join("pixi.toml"), "[workspace]\nname = \"proj\"\n").unwrap();
    std::fs::write(f.work().join("pixi.lock"), "x\n").unwrap();
    git(&["add", "arms.py", "pixi.toml", "pixi.lock"]);
    git(&["commit", "-qm", "one"]);
    let first = git(&["rev-parse", "HEAD"]);
    std::fs::write(f.work().join("arms.py"), "print(2)\n").unwrap();
    git(&["commit", "-qam", "two"]);
    let second = git(&["rev-parse", "HEAD"]);
    git(&["init", "-q", "--bare", &origin]);
    git(&["remote", "add", "origin", &origin]);
    git(&["push", "-q", "origin", "main"]);
    std::fs::create_dir_all(f.dir.join("home/.config/jobs")).unwrap();
    std::fs::write(f.dir.join("home/.config/jobs/machines.toml"), "[m1]\nssh = \"nohost.invalid\"\nroot = \"/r\"\nthreads = 4\n").unwrap();
    std::fs::create_dir_all(f.dir.join("shim")).unwrap();
    job::core::exe::write_exe(&f.dir.join("shim/ssh"), "#!/bin/sh\necho shim-no-network >&2\nexit 255\n", 0o755).unwrap();
    let path = format!("{}:{}", f.dir.join("shim").display(), std::env::var("PATH").unwrap());
    let run = |id: &str| f.job_on_path(&["run", "--why", "gate test", "--step", "arms", "--eta", "3h", "--on", "m1", "--review", id, "--", "python3", "arms.py"], Some(path.clone()));
    let report = go("arms", "arms.py");
    f.agent("nocommit", BRIEF, &[], Some(&report));
    refused(&run("nocommit"), "name a commit");
    f.agent("old", &format!("{BRIEF} At commit {}.", &first[..9]), &[], Some(&report));
    refused(&run("old"), "differs");
    // the reviewed commit holds the same content as the one that runs: the gate passes, and the run stops at the (absent) machine
    f.agent("same", &format!("{BRIEF} At commit {}.", &second[..7]), &[], Some(&report));
    refused(&run("same"), "shim-no-network");
}

#[test]
fn a_review_of_a_same_named_script_elsewhere_is_refused() {
    let f = Fx::new("path");
    for d in ["a", "old"] {
        std::fs::create_dir_all(f.work().join(d)).unwrap();
        f.script(&format!("{d}/arms.py"), T_SCRIPT);
    }
    let run = |id: &str| f.hold("arms", "3h", Some(id), &["python3", "a/arms.py"]);
    f.agent("other", "Review step arms: the script old/arms.py.", &[], Some(&go("arms", "old/arms.py")));
    refused(&run("other"), "does not name the script a/arms.py");
    f.agent("bare", "Review step arms: the script arms.py.", &[], Some(&go("arms", "a/arms.py")));
    refused(&run("bare"), "does not name the script a/arms.py");
    f.agent("short", "Review step arms: the script a/arms.py.", &[], Some(&go("arms", "arms.py")));
    refused(&run("short"), "`Run verdict (arms, a/arms.py): go`");
    let absolute = f.work().canonicalize().unwrap().join("a/arms.py").display().to_string();
    f.agent("abs", &format!("Review step arms: the script {absolute}."), &[], Some(&go("arms", "a/arms.py")));
    assert!(f.record(&run("abs"))["review"]["script"].as_str().unwrap().ends_with("/a/arms.py"));
    f.agent("dot", "Review step arms: `./a/arms.py`", &[], Some(&go("arms", "a/arms.py")));
    assert!(run("dot").status.success());
}

#[test]
fn a_withdrawn_or_reopened_review_is_refused() {
    let f = Fx::new("reopened");
    let line = go("arms", "arms.py");
    let run = |id: &str| f.hold("arms", "3h", Some(id), &["python3", "arms.py"]);
    let back = |n: &str, message: &str, error: bool| {
        [
            json!({"type": "assistant", "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": n, "name": "SubagentHandback", "input": {"message": message}}]}}),
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": n, "content": "x", "is_error": error}]}}),
        ]
    };
    for (id, meta) in [("resumed", false), ("meta", true)] {
        f.agent(id, BRIEF, &[], Some(&line));
        f.append(id, &[json!({"type": "user", "isMeta": meta, "message": {"role": "user", "content": "The coordinator sent a message: look at the seed too."}})]);
        refused(&run(id), "the review was reopened and has not ended");
    }
    // the next successful hand-back is the report
    f.append("meta", &back("h2", "The seed is wrong.\nRun verdict (arms, arms.py): fix first", false));
    refused(&run("meta"), "fix first");
    f.append("resumed", &back("h3", &line, false));
    assert!(run("resumed").status.success());
    // a hand-back that the tool refused does not count
    f.agent("error", BRIEF, &[], None);
    f.append("error", &back("h4", &line, true));
    refused(&run("error"), "has not ended");
    f.agent("earlier", BRIEF, &[], Some("Run verdict (arms, arms.py): fix first"));
    f.append("earlier", &back("h5", &line, true));
    refused(&run("earlier"), "fix first");
}

#[test]
fn the_script_is_the_file_the_interpreter_runs() {
    let f = Fx::new("interpreter");
    f.script("cfg.json", T_SCRIPT);
    f.agent("rev", BRIEF, &[], Some(&go("arms", "arms.py")));
    let rec = f.record(&f.hold("arms", "3h", Some("rev"), &["env", "CFG=cfg.json", "python3", "arms.py"]));
    assert!(rec["review"]["script"].as_str().unwrap().ends_with("/arms.py"), "{rec}");
    assert_eq!(rec["review"]["files"].as_array().unwrap().len(), 2, "{rec}");
}

#[test]
fn job_again_of_a_long_run_goes_through_the_gate() {
    let f = Fx::new("again");
    f.agent("rev", BRIEF, &[], Some(&go("arms", "arms.py")));
    let id = f.record(&f.hold("arms", "3h", Some("rev"), &["python3", "arms.py"]))["id"].as_str().unwrap().to_string();
    let again = || f.job(&["again", &id]);
    let out = |o: &Output| format!("{}{}", text(&o.stdout), text(&o.stderr));
    let o = again();
    assert_eq!(f.record(&o)["review"]["agent"].as_str(), Some("rev"));
    let no = |words: &str| {
        let o = again();
        assert!(!o.status.success() && out(&o).contains(words), "no `{words}` in: {}", out(&o));
    };
    f.touch("arms.py", 1_800_000_000);
    no("changed since the review");
    f.touch("arms.py", T_SCRIPT);
    f.edit(&id, |r| {
        r.insert("review".into(), json!("unchecked: x"));
    });
    no("a run over 2 hours needs");
    // an older binary's record: the new job is this one's all the same
    f.edit(&id, |r| {
        r.remove("review");
        r.remove("review_gate");
    });
    no("a run over 2 hours needs");
}
