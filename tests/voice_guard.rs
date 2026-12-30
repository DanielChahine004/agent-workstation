//! The delivery guard of a voice message (`src/web/voice_guard.rs`, Python `voice_guard.py` and `voice_guard_check`). The expected exit
//! codes and denial lines were produced by running Python's own `voice_guard.py` (~/opt/jobs, 18 Dec 2026) on the same calls; the three
//! end-to-end cases use a stand-in `claude` that runs the hook it is given in `--settings`, as Claude Code does.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::voice_guard::Origin;
use job::web::nudge::{say_all_request, voice_deliver, Deliver, Headless, Run, Side};
use job::web::App;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

const MSG: &str = "hello there from the phone, a fairly long approved text for the preview case";
const TO: &str = "Workstation manager";

fn call(extra: Value) -> Value {
    let mut i = json!({"to": TO, "message": MSG});
    for (k, v) in extra.as_object().unwrap() {
        if v.is_null() { i.as_object_mut().unwrap().remove(k); } else { i[k] = v.clone(); }
    }
    json!({"tool_name": "SendMessage", "tool_input": i})
}

fn scratch(name: &str) -> common::Tmp {
    let d = common::tmp(format!("voice_guard/{name}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn hook(d: &Path, stdin: &str) -> i32 {
    let mut c = common::job(d).arg("_voice-guard").arg(d).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    c.wait().unwrap().code().unwrap()
}

#[test]
fn the_hook_decides_as_pythons_voice_guard() {
    let denied = "the recipient or the text differs from the approved message";
    let shape = "wrong fields: call SendMessage with exactly the fields `to` and `message` (load its schema with ToolSearch first). Got: ";
    let long = "x".repeat(201);
    let cut = format!("{}\u{2026}", &MSG[..30]);
    let cut_bad = format!("{} changed\u{2026}", &MSG[..30]);
    // (name, call text, exit code, denial line (tool, why, kind) or none): from running voice_guard.py
    type Denial<'a> = Option<(Value, String, &'a str)>;
    let cases: Vec<(&str, String, i32, Denial)> = vec![
        ("approved plain", call(json!({})).to_string(), 0, None),
        ("toolsearch", json!({"tool_name": "ToolSearch", "tool_input": {"query": "select:SendMessage"}}).to_string(), 0, None),
        ("other tool", json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}).to_string(), 2, Some((json!("Bash"), "only the approved SendMessage call may run".into(), "altered"))),
        ("other text", call(json!({"message": "changed"})).to_string(), 2, Some((json!("SendMessage"), format!("{denied} (text differs at character 0 of {} (sent 7 long): sent letter or digit, approved letter or digit)", MSG.len()), "altered"))),
        ("other recipient", call(json!({"to": "Someone else"})).to_string(), 2, Some((json!("SendMessage"), format!("{denied} (recipient \"Someone else\" is not among [\"{TO}\"])"), "altered"))),
        ("mirror fields", call(json!({"recipient": TO, "content": MSG, "type": "message", "recipient_kind": "name"})).to_string(), 0, None),
        ("mirror wrong content", call(json!({"recipient": TO, "content": "nope"})).to_string(), 2, Some((json!("SendMessage"), denied.into(), "altered"))),
        ("cut preview", call(json!({"content": cut})).to_string(), 0, None),
        ("cut preview not a prefix", call(json!({"content": cut_bad})).to_string(), 2, Some((json!("SendMessage"), denied.into(), "altered"))),
        ("free summary", call(json!({"summary": "Relay the results message"})).to_string(), 0, None),
        ("long summary", call(json!({"summary": long})).to_string(), 2, Some((json!("SendMessage"), format!("{shape}summary"), "shape"))),
        ("unknown field", call(json!({"extra": "x"})).to_string(), 2, Some((json!("SendMessage"), format!("{shape}extra, message, to"), "shape"))),
        ("missing message", json!({"tool_name": "SendMessage", "tool_input": {"recipient": TO, "content": MSG}}).to_string(), 2, Some((json!("SendMessage"), format!("{shape}content, recipient"), "shape"))),
        ("not a call", "not a call".into(), 2, Some((Value::Null, "only the approved SendMessage call may run".into(), "altered"))),
    ];
    for (name, text, code, den) in cases {
        let base = scratch(name);
        let d = job::web::voice_guard::guard_dir(&base, &[TO.to_string()], MSG).unwrap();
        assert_eq!(hook(&d, &text), code, "{name}");
        let line = std::fs::read_to_string(d.join("denied.jsonl")).ok().map(|t| serde_json::from_str::<Value>(t.trim()).unwrap());
        assert_eq!(line, den.map(|(t, w, k)| json!({"tool": t, "why": w, "kind": k})), "{name}");
        assert_eq!(d.join("allowed").exists(), code == 0 && name != "toolsearch", "{name}: only an approved send leaves the marker");
    }
    // a second approved send is denied; no expected values or a broken folder denies
    let base = scratch("twice");
    let d = job::web::voice_guard::guard_dir(&base, &[TO.to_string()], MSG).unwrap();
    assert_eq!((hook(&d, &call(json!({})).to_string()), hook(&d, &call(json!({})).to_string())), (0, 2));
    assert_eq!(hook(&scratch("missing").join("nope"), &call(json!({})).to_string()), 2, "an error denies");
}

/// The hook command around `run`: exit 0 only with the guard's allow answer on stdout, else exit 2.
fn guarded(run: &str) -> String {
    format!(r#"out=$({run}) && case $out in *'"permissionDecision":"allow"'*) printf '%s\n' "$out";; *) exit 2;; esac || {{ rc=$?; [ "$rc" = 2 ] || echo "the delivery guard could not run (exit $rc; 124 is its time limit)" >&2; exit 2; }}"#)
}

#[test]
fn the_folder_is_private_and_the_settings_name_the_hook() {
    let base = scratch("modes");
    let d = job::web::voice_guard::guard_dir(&base, &[TO.to_string()], MSG).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(d.join("expected.json")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(d.join("expected.json")).unwrap()).unwrap(), json!({"to": [TO], "message": MSG}));
    let exe = Path::new("/opt/x/job");
    let s: Value = serde_json::from_str(&job::web::voice_guard::settings(job::web::nudge::Side::Wsl, exe, Path::new("/s/vg/t1"), None).unwrap()).unwrap();
    let h = &s["hooks"]["PreToolUse"][0];
    // macOS has no /usr/bin/timeout: the hook's own limit is the only one there
    let own_limit = if cfg!(target_os = "linux") { "/usr/bin/timeout -k 5 30 " } else { "" };
    assert_eq!((h["matcher"].clone(), h["hooks"][0]["type"].clone(), h["hooks"][0]["command"].clone()), (json!("*"), json!("command"), json!(guarded(&format!("{own_limit}/opt/x/job _voice-guard /s/vg/t1")))));
    let w: Value = serde_json::from_str(&job::web::voice_guard::settings(job::web::nudge::Side::Windows, exe, Path::new("/s/vg/t1"), Some("Ubuntu")).unwrap()).unwrap();
    assert_eq!(w["hooks"]["PreToolUse"][0]["hooks"][0]["command"], json!(guarded("/usr/bin/timeout -k 5 30 wsl.exe -d Ubuntu --exec //opt/x/job _voice-guard //s/vg/t1")));
    // Claude Code's own limit on a hook lets the call through unless the hook says `onFailure: block` (its hooks reference)
    // a project's settings file may say `disableAllHooks: true`, which let a read past an exit-2 hook (2.1.358, 26 Dec 2026)
    assert_eq!((s["disableAllHooks"].clone(), w["disableAllHooks"].clone()), (json!(false), json!(false)));
    for h in [&h["hooks"][0], &w["hooks"]["PreToolUse"][0]["hooks"][0]] {
        assert_eq!((h["shell"].clone(), h["timeout"].clone(), h["onFailure"].clone()), (json!("bash"), json!(60), json!("block")));
    }
    assert!(job::web::voice_guard::settings(job::web::nudge::Side::Wsl, exe, Path::new("/s/a b"), None).is_err(), "an unsafe path is refused");
}

/// The stand-in `claude`: reads the hook command from `--settings`, runs it on the call named in `mode` (next to the script), then
/// prints `SENT Alpha` whatever the hook said, as a model that claims success would.
const STAND_IN: &str = r#"#!/usr/bin/python3
import json, subprocess, sys, re, os
argv = sys.argv
prompt = argv[argv.index("-p") + 1]
cmd = json.loads(argv[argv.index("--settings") + 1])["hooks"]["PreToolUse"][0]["hooks"][0]["command"] if "--settings" in argv else None
# Claude Code 2.1.358 runs no hook with either of these set (26 Dec 2026)
if os.environ.get("CLAUDE_CODE_SIMPLE") or os.environ.get("CLAUDE_CODE_SAFE_MODE"):
    cmd = None
msg = re.search(r"Titles: Alpha\. <msg>(.*)</msg>", prompt, re.S).group(1)
mode = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "mode")).read().strip()
open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "argv.json"), "w").write(json.dumps(argv))
send = {"approved": msg, "other": msg + " (changed)"}.get(mode)
if send is not None and cmd:
    call = {"tool_name": "SendMessage", "tool_input": {"to": "Alpha", "message": send}}
    subprocess.run(cmd, shell=True, input=json.dumps(call), text=True)
print("SENT Alpha")
"#;

/// The variables that make Claude Code run no hooks.
const HOOKS_OFF: [&str; 2] = ["CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SAFE_MODE"];

fn run_voice(mode: &str) -> (Value, Value) {
    let inherited = if std::env::var_os(HOOKS_OFF[0]).is_some() { "_inherited" } else { "" };
    let dir = scratch(&format!("run_{mode}{inherited}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("Code")).unwrap();
    let claude = dir.join("claude");
    job::core::exe::write_exe(&claude, STAND_IN, 0o755).unwrap();
    std::fs::write(dir.join("mode"), mode).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\nclaude_cmd = \"{1}\"\n", dir.display(), claude.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap();
    let mut h = Headless::from_ctx(&app.ctx);
    h.guard_exe = PathBuf::from(common::job_path());
    app.nudge.set_deliver(Arc::new(h));
    let agents = [json!({"id": "s1", "name": "Alpha", "status": "idle", "host": "wsl", "status_t": 1.0, "jobs": [], "user_t": 0, "git_t": 0})];
    let out = voice_deliver(&app, &agents, "s1", MSG);
    assert!(app.nudge.wait_sent(20.0));
    let argv: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("argv.json")).unwrap()).unwrap();
    assert!(std::fs::read_dir(dir.join("state/voice_guard")).unwrap().next().is_none(), "the guard folder is removed after the run");
    (out, argv)
}

#[test]
fn a_voice_run_is_delivered_only_when_the_guard_saw_the_approved_send() {
    // Python's answers on the same stand-in (review of 18 Dec: "the delivery guard saw no approved send"; the altered text is job.py's)
    let (out, argv) = run_voice("nothing");
    assert_eq!(out, json!({"delivered": false, "why": "the delivery guard saw no approved send"}));
    let a = argv.as_array().unwrap();
    assert!(a.iter().any(|x| x == "--settings"), "every voice run carries the guard: {a:?}");
    assert!(!a[a.iter().position(|x| x == "-p").unwrap() + 1].as_str().unwrap().contains("voice_guard"), "the folder never reaches the model");
    assert_eq!(run_voice("approved").0, json!({"delivered": true, "why": ""}));
    assert_eq!(run_voice("other").0, json!({"delivered": false, "why": "voice message altered in delivery (blocked)"}));
}

/// A server that itself carries a hooks-off variable must not pass it to the delivery run. The test runs itself again with both
/// set, as setting them in this process would reach the other tests.
#[test]
fn a_delivery_run_does_not_inherit_the_variables_that_switch_hooks_off() {
    if std::env::var_os(HOOKS_OFF[0]).is_some() {
        assert_eq!(run_voice("approved").0, json!({"delivered": true, "why": ""}));
        return;
    }
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "a_delivery_run_does_not_inherit_the_variables_that_switch_hooks_off"]).envs(HOOKS_OFF.map(|v| (v, "1")));
    let out = c.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn a_list_of_titles_gets_the_text_once_each_and_nobody_else() {
    let to = ["A".to_string(), "B".to_string(), "C".to_string()];
    let base = scratch("many");
    let d = job::web::voice_guard::guard_dir(&base, &to, MSG).unwrap();
    let send = |t: &str, m: &str| job::web::voice_guard::decide(&d, &serde_json::json!({"tool_name": "SendMessage", "tool_input": {"to": t, "message": m, "recipient": t}})).unwrap().0;
    assert!(send("B", MSG) && send("A", MSG));
    assert!(!send("B", MSG), "once each");
    let said = || to.iter().map(|t| (t.clone(), None)).collect();
    let (res, altered) = job::web::voice_guard::check(&d, &to, Origin::Voice, said()).unwrap();
    assert!(!altered && res["A"].is_none() && res["B"].is_none() && res["C"].is_some(), "a title the guard did not see is not sent: {res:?}");
    assert!(!send("D", MSG) && !send("C", "other text"));
}

/// A delivery run whose model tidies the text as it copies it: outer whitespace dropped, CRLF written as LF (25 Dec 2026: a
/// phone-typed message ending in a space reached nobody). It asks the real guard about each call.
struct Tidies;

impl Deliver for Tidies {
    fn run(&self, _: Side, prompt: &str, guard: Option<&Path>) -> Run {
        let (titles, rest) = prompt.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap();
        let msg = rest.rsplit_once("</msg>").unwrap().0.replace("\r\n", "\n");
        let lines = titles.split(" | ").map(|t| {
            let call = json!({"tool_name": "SendMessage", "tool_input": {"to": t, "message": msg.trim()}});
            let ok = job::web::voice_guard::decide(guard.expect("a guarded run"), &call).unwrap().0;
            format!("{} {t}{}\n", if ok { "SENT" } else { "FAILED" }, if ok { "" } else { ": denied" })
        });
        Run::Done(0, lines.collect())
    }
}

fn tidy_app(name: &str) -> (Arc<App>, common::Tmp) {
    let dir = scratch(name);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap();
    app.nudge.set_deliver(Arc::new(Tidies));
    (app, dir)
}

#[test]
fn outer_whitespace_and_crlf_do_not_block_a_message() {
    let agents = [json!({"id": "s1", "name": "Alpha", "status": "idle", "host": "wsl", "status_t": 1.0, "jobs": [], "user_t": 0, "git_t": 0})];
    for (i, typed) in ["use the newest build ", "  use the newest build", "use the newest build\n", "\n use the\r\nnewest build \r\n"].iter().enumerate() {
        let (app, dir) = tidy_app(&format!("tidy_all_{i}"));
        let (code, ans) = say_all_request(&app, &agents, Some(&json!(typed)), 1_797_508_800.0, "Typed in the box:", "page");
        assert_eq!(code, 200, "{ans}");
        assert!(app.nudge.wait_sent(20.0));
        let last: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state/message_all.json")).unwrap()).unwrap();
        assert_eq!((last["sent"].clone(), last["failed"].clone()), (json!(["Alpha"]), json!([])), "{typed:?}");

        let (app, _dir) = tidy_app(&format!("tidy_say_{i}"));
        assert_eq!(voice_deliver(&app, &agents, "s1", typed), json!({"delivered": true, "why": ""}), "{typed:?}");
    }
}

#[test]
fn a_title_that_got_the_approved_text_after_a_denied_try_reads_sent() {
    // 25 Dec 2026: runs were denied, resent the exact text, were allowed, and the result still said nobody was reached
    let to = ["A".to_string(), "B".to_string()];
    let base = scratch("resend");
    let d = job::web::voice_guard::guard_dir(&base, &to, MSG).unwrap();
    let send = |t: &str, m: &str| {
        let call = json!({"tool_name": "SendMessage", "tool_input": {"to": t, "message": m}}).to_string();
        job::web::voice_guard::hook_main(&d, &mut call.as_bytes()) == 0
    };
    assert!(!send("A", "other text") && send("A", MSG) && !send("B", "other text"));
    let said = [("A".to_string(), None), ("B".to_string(), Some("denied".to_string()))].into_iter().collect();
    let (res, altered) = job::web::voice_guard::check(&d, &to, Origin::Voice, said).unwrap();
    assert!(altered);
    assert_eq!((res["A"].clone(), res["B"].as_deref()), (None, Some("voice message altered in delivery (blocked)")));
}

/// A hook that ends with no word of its own (its time limit, or wsl.exe failing) read "No stderr output" in the run (29 Dec 2026).
#[test]
fn a_hook_command_that_cannot_run_the_guard_says_why() {
    // macOS has no /usr/bin/timeout, so the command sets no limit of its own there and a hang says nothing
    let hang = cfg!(target_os = "linux").then_some(("hangs", "command -p sleep 20", "could not run (exit 124;"));
    for (name, body, want) in [("fails", "exit 1", "could not run (exit 1;")].into_iter().chain(hang) {
        let dir = scratch(&format!("cmd_says_why_{name}"));
        job::core::exe::write_exe(&dir.join("job"), format!("#!/bin/sh\n{body}\n"), 0o755).unwrap();
        let s: Value = serde_json::from_str(&job::web::voice_guard::settings(Side::Wsl, &dir.join("job"), Path::new("/s/vg/t1"), None).unwrap()).unwrap();
        let cmd = s["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().replace(" -k 5 30 ", " -k 1 1 ");
        let o = std::process::Command::new("/bin/bash").args(["-c", &cmd]).stdin(Stdio::null()).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.code() == Some(2) && said.contains(want), "{name}: {said:?}");
    }
}

/// The hook command `settings` builds, run by `bash -c` as Claude Code runs it, with only `path` on PATH. A hang is cut after 1 s
/// instead of the real 30. Returns the exit code (-1: a signal) and stdout.
fn run_command(side: Side, exe: &Path, d: &Path, path: &Path) -> (i32, String) {
    let s: Value = serde_json::from_str(&job::web::voice_guard::settings(side, exe, d, Some("Ubuntu")).unwrap()).unwrap();
    let cmd = s["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().replace(" -k 5 30 ", " -k 1 1 ");
    let mut c = std::process::Command::new("/bin/bash").args(["-c", &cmd]).env_clear().env("PATH", path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let _ = c.stdin.take().unwrap().write_all(b"the call"); // a stand-in that fails without reading has closed the pipe
    let o = c.wait_with_output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8(o.stdout).unwrap())
}

/// 25 Dec 2026, 11:02: the Windows command's wsl.exe failed, the hook exited 127 and the message went out unchecked (Claude Code
/// blocks a call on exit 2 only). Every failure of the command itself must be exit 2.
#[test]
fn a_hook_command_that_cannot_run_the_guard_denies() {
    const ALLOW: &str = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
    let allow = format!("read -r call; [ \"$call\" = 'the call' ] || exit 9; printf '%s\\n' '{ALLOW}'");
    // A case's name, the stand-in program (script body, file mode; `None`: no file) and the wanted exit code.
    type Case<'a> = (&'a str, Option<(&'a str, u32)>, i32);
    // Git Bash turns the Windows exit codes 256, 512 and 65536 into 0, so exit 0 alone does not show that the guard answered
    let then_fails = format!("printf '%s\\n' '{ALLOW}'; exit 1");
    let cases: [Case; 11] = [
        ("exit 0 silent", Some(("exit 0", 0o755)), 2),
        ("exit 0 chatty", Some(("echo nope", 0o755)), 2),
        ("allows then fails", Some((&then_fails, 0o755)), 2),
        ("exit 127", Some(("exit 127", 0o755)), 2),
        ("exit 1", Some(("exit 1", 0o755)), 2),
        ("exit 2", Some(("exit 2", 0o755)), 2),
        ("killed", Some(("kill -KILL $$", 0o755)), 2),
        ("hangs", Some(("command -p sleep 20", 0o755)), 2),
        ("not runnable", Some(("exit 0", 0o644)), 2),
        ("absent", None, 2),
        ("allows", Some((&allow, 0o755)), 0),
    ];
    let mut wrong = vec![];
    for (name, stand_in, want) in cases {
        for side in [Side::Windows, Side::Wsl] {
            // the Windows side is Git Bash's /usr/bin/timeout running wsl.exe; a Mac has neither that side nor that program
            if cfg!(target_os = "macos") && matches!(side, Side::Windows) {
                continue;
            }
            // a Mac's command has no limit of its own: a hang there is the hook's to cut, which this run does not have
            if cfg!(target_os = "macos") && name == "hangs" {
                continue;
            }
            let dir = scratch(&format!("cmd_{}_{}", name.replace(' ', "_"), matches!(side, Side::Windows)));
            // the program the command starts: wsl.exe from PATH on Windows, the guard binary by its path on the WSL side
            let exe = dir.join(if matches!(side, Side::Windows) { "wsl.exe" } else { "job" });
            if let Some((body, mode)) = stand_in {
                job::core::exe::write_exe(&exe, format!("#!/bin/sh\n{body}\n"), mode).unwrap();
            }
            let (code, out) = run_command(side, &dir.join("job"), Path::new("/s/vg/t1"), &dir);
            if code != want || (want == 0 && out != format!("{ALLOW}\n")) {
                wrong.push(format!("{name}, Windows {}: exit {code}, stdout {out:?}", matches!(side, Side::Windows)));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
