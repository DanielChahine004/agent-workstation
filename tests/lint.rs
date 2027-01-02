//! The source lints (silent fallbacks, `:has()` on the page's root, the Map's fade-in rules, dead page code) run with `cargo test`, so they cannot be skipped (plan/fault_log.md, "Rust core substituted defaults on errors").
mod common;

use std::path::Path;
use std::process::Command;

fn lint(root: &Path) -> (bool, String) {
    let tool = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/check_fallbacks.py");
    let o = Command::new("python3").arg(tool).arg(root).output().expect("python3 runs");
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
}

#[test]
fn src_has_no_unannotated_fallback() {
    let (ok, out) = lint(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    assert!(ok, "silent fallbacks in src/ (fix the code, or add `// fallback: <why>`):\n{out}");
}

/// The Windows helper (winhelp/, its own crate, built and tested on Windows) passes the same lint.
#[test]
fn winhelp_src_has_no_unannotated_fallback() {
    let (ok, out) = lint(&Path::new(env!("CARGO_MANIFEST_DIR")).join("winhelp/src"));
    assert!(ok, "silent fallbacks in winhelp/src/ (fix the code, or add `// fallback: <why>`):\n{out}");
}

/// No `:has()` on html, body or :root in the page's and the add-ons' CSS (tools/check_root_has.py), and the check's own cases.
#[test]
fn page_css_has_no_has_on_the_root() {
    for script in ["tools/check_root_has.py", "tools/test_check_root_has.py"] {
        let o = Command::new("python3").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(script)).output().expect("python3 runs");
        assert!(o.status.success(), "{script}:\n{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
}

/// A part inside a Map box or figure with a transition is named in the fade-in rule, and no `.ent *` rule (tools/check_map_fade.py), and the check's own cases.
#[test]
fn map_fade_in_rules_cover_every_part() {
    for script in ["tools/check_map_fade.py", "tools/test_check_map_fade.py"] {
        let o = Command::new("python3").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(script)).output().expect("python3 runs");
        assert!(o.status.success(), "{script}:\n{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
}

/// No script name or CSS `#id` in the page that nothing uses (tools/check_dead_page.py), and the check's own cases.
#[test]
fn page_has_no_dead_code() {
    for script in ["tools/check_dead_page.py", "tools/test_check_dead_page.py"] {
        let o = Command::new("python3").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(script)).output().expect("python3 runs");
        assert!(o.status.success(), "{script}:\n{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
}

/// No colour the page gives our own sessions, projects and jobs looks like other users' grey (tools/check_palette.py), and the check's own cases.
#[test]
fn own_colours_are_never_near_grey() {
    for script in ["tools/check_palette.py", "tools/test_check_palette.py"] {
        let o = Command::new("python3").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(script)).output().expect("python3 runs");
        assert!(o.status.success(), "{script}:\n{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
}

/// No route reads every job record for itself (tools/check_record_scans.py): the check on src/web, and the lines it must refuse.
#[test]
fn web_reads_job_records_only_through_the_shared_cache() {
    let run = |root: &Path| {
        let tool = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/check_record_scans.py");
        let o = Command::new("python3").arg(tool).arg(root).output().expect("python3 runs");
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
    };
    let (ok, out) = run(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/web"));
    assert!(ok, "{out}");
    let forms = [
        ("scan_all", "        let scan = all_jobs(&app.ctx.state)?;\n"),
        ("scan_ctx", "        let jobs = ctx.jobs()?;\n"),
        ("scan_facts", "    let found = match facts::read(ctx) {\n"),
        ("scan_own_cache", "    let mut cache = JobCache::new();\n"),
        ("scan_default_cache", "    let mut cache = JobCache::default();\n"),
        ("scan_own_shared", "    let jobs = SharedJobs::default();\n"),
        ("scan_live", "    let live = store.live_jobs()?;\n"),
        ("scan_sampler", "    let s = Sampler::new(now, storage, Default::default());\n"),
        ("scan_empty_reason", "    let live = store.live_jobs()?; // record-scan:\n"),
    ];
    for (name, text) in forms {
        let d = scratch(name, text);
        let (ok, out) = run(&d);
        assert!(!ok && out.contains("a.rs:1:"), "{name}: {out}");
        let _ = std::fs::remove_dir_all(&d);
    }
    let d = scratch("scan_marked", "    let live = store.live_jobs()?; // record-scan: a tap on a card\n");
    let (ok, out) = run(&d);
    assert!(ok, "a marked line with its reason is allowed: {out}");
    let _ = std::fs::remove_dir_all(&d);
}

/// A job's runner reads no record it does not need: the same check on src/run, where a full read is allowed only marked.
#[test]
fn the_runner_reads_job_records_only_through_its_own_reader() {
    let tool = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/check_record_scans.py");
    let run = |root: &Path| Command::new("python3").arg(&tool).arg(root).output().expect("python3 runs");
    let o = run(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/run"));
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let d = scratch("scan_tests_only", "#[cfg(test)]\nmod tests {\n    fn f() { all_jobs(&st); }\n}\n");
    assert!(run(&d).status.success(), "a test module is not looked at");
    let _ = std::fs::remove_dir_all(&d);
}

fn scratch(name: &str, text: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("jobrs-test-lint-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("a.rs"), text).unwrap();
    d
}

/// Each case is a line the lint must catch, with the review finding or the form it stands for.
const FORMS: [(&str, &str); 39] = [
    // the two stage 2b mistakes
    ("cwd", "fn f() {\n    let cwd = std::env::current_dir().unwrap_or_default();\n}\n"),
    ("cgroup", "fn f(p: &str) -> u64 {\n    std::fs::read_to_string(p).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0)\n}\n"),
    // the older forms
    ("let", "fn f() {\n    let _ = std::fs::remove_file(\"x\");\n}\n"),
    ("okq", "fn f() -> Option<u64> {\n    std::fs::read_to_string(\"x\").ok()?;\n    None\n}\n"),
    // the forms the stage 3 reviews found missed
    ("ok_and_then", "fn f(p: &str) -> Option<u64> {\n    std::fs::read_to_string(p).ok().and_then(|t| t.parse().ok())\n}\n"),
    ("ok_flatten", "fn f(v: Vec<Result<u8, ()>>) -> Vec<u8> {\n    v.into_iter().map(|r| r.ok()).flatten().collect()\n}\n"),
    ("if_let_ok", "fn f(p: &str) -> u64 {\n    if let Ok(t) = std::fs::read_to_string(p) {\n        t.len() as u64\n    } else {\n        0\n    }\n}\n"),
    ("if_let_some_else", "fn f(o: Option<u64>) -> u64 {\n    if let Some(v) = o {\n        v\n    } else {\n        0\n    }\n}\n"),
    ("let_ok_else", "fn f(v: &[String]) {\n    for p in v {\n        let Ok(t) = std::fs::read_to_string(p) else { continue };\n        drop(t);\n    }\n}\n"),
    ("match_err_arm", "fn f(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        Err(_) => 0,\n    }\n}\n"),
    ("unwrap_or_else_closure", "fn f(p: &str) -> String {\n    std::fs::read_to_string(p).unwrap_or_else(|_| String::new())\n}\n"),
    ("filter_map_result_ok", "fn f(v: Vec<Result<u8, ()>>) -> Vec<u8> {\n    v.into_iter().filter_map(Result::ok).collect()\n}\n"),
    ("flatten_read_dir", "fn f() {\n    for e in std::fs::read_dir(\"/\").unwrap().flatten() {\n        drop(e);\n    }\n}\n"),
    ("ok_unused", "fn f() {\n    let r = std::fs::remove_file(\"x\").ok();\n    drop(r);\n}\n"),
    ("underscore_assign", "fn f() {\n    _ = std::fs::remove_file(\"x\");\n}\n"),
    ("map_or", "fn f(o: Option<u64>) -> u64 {\n    o.map_or(0, |v| v + 1)\n}\n"),
    ("ok_in_closure", "fn f(v: &[&str]) -> Vec<u64> {\n    v.iter().filter_map(|x| x.parse().ok()).collect()\n}\n"),
    ("note_in_string", "fn f(o: Option<u64>) -> u64 {\n    let m = \"// fallback: this text is only a string literal\"; o.unwrap_or(m.len() as u64)\n}\n"),
    // the forms the stage 3 fix round 2 review found missed (spacing, naming, matching, a nonsense note, a one-line cfg(test) item)
    ("let_named_underscore", "fn f() {\n    let _ignored = std::fs::remove_file(\"x\");\n}\n"),
    ("drop_result", "fn f() {\n    drop(std::fs::remove_file(\"x\"));\n}\n"),
    ("err_named_underscore", "fn f(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        Err(_e) => 0,\n    }\n}\n"),
    ("err_dots", "fn f(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        Err(..) => 0,\n    }\n}\n"),
    ("err_bound_and_dropped", "fn f(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        Err(e) => 0,\n    }\n}\n"),
    ("wild_arm_default", "fn f(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        _ => 0,\n    }\n}\n"),
    ("is_ok", "fn f() -> bool {\n    std::fs::remove_file(\"x\").is_ok()\n}\n"),
    ("unwrap_or_path_call", "fn f(o: Option<u64>) -> u64 {\n    Option::unwrap_or(o, 0)\n}\n"),
    ("result_ok_path_call", "fn f(r: Result<u8, ()>) -> Option<u8> {\n    Result::ok(r)\n}\n"),
    ("ok_space", "fn f(p: &str) -> Option<String> {\n    std::fs::read_to_string(p).ok ()\n}\n"),
    ("ok_split_lines", "fn f(p: &str) -> Option<String> {\n    std::fs::read_to_string(p)\n        .ok\n        ()\n}\n"),
    ("if_let_ok_space", "fn f(p: &str) -> u64 {\n    if let Ok (t) = std::fs::read_to_string(p) {\n        t.len() as u64\n    } else {\n        0\n    }\n}\n"),
    ("unwrap_or_space", "fn f(o: Option<u64>) -> u64 {\n    o.unwrap_or (0)\n}\n"),
    ("or_else_ok", "fn f(p: &str) -> Result<String, ()> {\n    std::fs::read_to_string(p).or_else(|_| Ok(String::new()))\n}\n"),
    ("if_let_err", "fn f(p: &str) {\n    if let Err(_) = std::fs::read_to_string(p) {}\n}\n"),
    ("if_let_some_else_suffixed", "fn f(o: Option<u64>) -> u64 {\n    if let Some(v) = o {\n        v\n    } else {\n        0u64\n    }\n}\n"),
    ("let_some_else_return", "fn f(m: &std::collections::HashMap<u8, u64>) -> u64 {\n    let Some(v) = m.get(&1) else { return 0 };\n    *v\n}\n"),
    ("none_arm_default", "fn f(o: Option<u64>) -> u64 {\n    match o {\n        Some(v) => v,\n        None => 0,\n    }\n}\n"),
    ("cfg_test_one_line_item", "#[cfg(test)] use std::fmt;\nfn f() { let _ = std::fs::remove_file(\"x\"); }\n"),
    ("nonsense_reason", "fn f(o: Option<u64>) -> u64 {\n    // fallback: a a a a\n    o.unwrap_or(0)\n}\n"),
    ("short_reason", "fn f(o: Option<u64>) -> u64 {\n    // fallback: x\n    o.unwrap_or(0)\n}\n"),
];

#[test]
fn lint_fails_on_every_planted_form_and_accepts_a_real_annotation() {
    for (name, text) in FORMS {
        let d = scratch(name, text);
        let (ok, out) = lint(&d);
        assert!(!ok, "{name}: the lint accepted a silent fallback:\n{out}");
        let _ = std::fs::remove_dir_all(&d);
        // a real note of four or more words, on the hit's own line or on the line above, is accepted; the two dodges are not
        if name == "note_in_string" || name == "short_reason" || name == "nonsense_reason" {
            continue;
        }
        // the lint names the hit's line (`a.rs:N:`); put the note on the line above it
        let n: usize = out.split("a.rs:").nth(1).and_then(|r| r.split(':').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{name}: no line in {out}"));
        let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
        lines.insert(n - 1, "    // fallback: the test says this is wanted here".into());
        let d2 = scratch(&format!("{name}-noted"), &lines.join("\n"));
        let (ok2, out2) = lint(&d2);
        assert!(ok2, "{name}: a note of 8 words was refused:\n{out2}");
        let _ = std::fs::remove_dir_all(&d2);
    }
}

#[test]
fn a_note_must_be_a_real_comment_of_four_words_and_covers_its_own_hit() {
    let ok = |text: &str, name: &str| {
        let d = scratch(name, text);
        let r = lint(&d);
        let _ = std::fs::remove_dir_all(&d);
        r.0
    };
    // three words: refused; four: accepted
    assert!(!ok("fn f(o: Option<u8>) -> u8 {\n    // fallback: three short words\n    o.unwrap_or(0)\n}\n", "w3"));
    assert!(ok("fn f(o: Option<u8>) -> u8 {\n    // fallback: now four short words\n    o.unwrap_or(0)\n}\n", "w4"));
    // a note on the same line, after the code
    assert!(ok("fn f(o: Option<u8>) -> u8 {\n    o.unwrap_or(0) // fallback: now four short words\n}\n", "same"));
    // a note a line too far above covers nothing
    assert!(!ok("fn f(o: Option<u8>) -> u8 {\n    // fallback: now four short words\n    let x = 1;\n    o.unwrap_or(x)\n}\n", "far"));
    // a note above a code line does not cover a hit two lines down in a later statement
    assert!(!ok("fn f(o: Option<u8>) -> u8 {\n    let y = 2; // fallback: now four short words\n    o.unwrap_or(y)\n}\n", "other-line"));
}

#[test]
fn lint_skips_cfg_test_blocks_only() {
    let d = scratch("cfgtest", "fn f() {}\n#[cfg(test)]\nmod t {\n    fn g() { let _ = 1; }\n}\nfn h() { let _ = 2; }\n");
    let (ok, out) = lint(&d);
    assert!(!ok && out.contains(":6:") && !out.contains(":4:"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_err_arm_that_returns_the_error_or_counts_the_fallback_is_not_a_hit() {
    let d = scratch(
        "err-arms",
        "fn f(p: &str) -> Result<u64, String> {\n    match std::fs::read_to_string(p) {\n        Ok(t) => Ok(t.len() as u64),\n        Err(e) => return Err(format!(\"{e}\")),\n    }\n}\n\
         fn g(p: &str) -> Result<u64, String> {\n    match std::fs::read_to_string(p) {\n        Ok(t) => Ok(t.len() as u64),\n        Err(e) => Err(e.to_string()),\n    }\n}\n\
         fn h(p: &str) -> u64 {\n    match std::fs::read_to_string(p) {\n        Ok(t) => t.len() as u64,\n        Err(e) => {\n            fallback::used(\"read\", &e.to_string(), \"zero\");\n            0\n        }\n    }\n}\n",
    );
    let (ok, out) = lint(&d);
    assert!(ok, "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

/// Stage 4 merge: the agents fixture `tests/data/agents/home/Code/alpha/correspondence.md` matched `.gitignore`, so it was in the part-B worktree
/// but in no commit, and the two agents tests failed in the merged checkout (plan/fault_log.md). A fixture Git would not keep fails here.
#[test]
fn no_test_data_file_is_ignored_by_git() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let o = Command::new("git").current_dir(root).args(["ls-files", "--others", "--ignored", "--exclude-standard", "--", "tests/data"]).output().expect("git runs");
    assert!(o.status.success(), "git ls-files: {}", String::from_utf8_lossy(&o.stderr));
    let ignored = String::from_utf8_lossy(&o.stdout);
    assert!(ignored.trim().is_empty(), "files under tests/data that .gitignore hides (add `!path` to .gitignore):\n{ignored}");
}

/// A user-manager call built directly would miss the XDG_RUNTIME_DIR that `core::userbus::command` fills in.
#[test]
fn every_user_manager_command_is_built_by_userbus() {
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            if p.ends_with("tests/lint.rs") || p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            if [r#"Command::new("systemctl")"#, r#"Command::new("systemd-run")"#].iter().any(|c| text.contains(c)) {
                bad.push(p);
            }
        }
    }
    assert!(bad.is_empty(), "use core::userbus::command for systemctl and systemd-run: {bad:?}");
}

/// Options only the GNU tools take, which failed the Mac CI: macOS `touch` has no `-d "N days ago"`, `date` no `-d TEXT`,
/// `stat` no `-c`, `find` no `-printf`. A test sets a file's time with `File::set_times`.
const GNU_ONLY: &str = r#"\btouch\b[^&;|]*[\s"]-d\b|\bdate\b[\s",\[\]()&.args]+-d\b|\bstat\b[\s",\[\]()&.args]+(-c|--format)\b|\bfind\b.*\s-printf\b"#;

#[test]
fn no_call_uses_an_option_only_gnu_tools_take() {
    let gnu = regex::Regex::new(GNU_ONLY).unwrap();
    // the two calls that failed, and their spellings in a shell line
    for planted in [r#"Command::new("touch").args(["-d", &x])"#, r#"Command::new("touch").args(["-m", "-d", "30 days ago"])"#, "touch -d '3 hours ago' f", "date -d yesterday", r#"Command::new("stat").args(["-c", "%s"])"#, "find . -printf %p"] {
        assert!(gnu.is_match(planted), "{planted}");
    }
    assert!(!gnu.is_match("touch a && cp -d b c") && !gnu.is_match("date +%F"));
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            if p.ends_with("tests/lint.rs") || p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            bad.extend(text.lines().enumerate().filter(|(_, l)| gnu.is_match(l)).map(|(n, l)| format!("{}:{}: {}", p.display(), n + 1, l.trim())));
        }
    }
    assert!(bad.is_empty(), "macOS tools do not take these options: {bad:#?}");
}

/// Why `text`, one file of tests/, could run the binary on the owner's `~/.config/job/config.toml` (empty: it cannot, as far
/// as this scan reads). The ways in are `tests/common`'s `job`, `job_in_home` and `isolated`, which give each run its own config.
fn reaches_the_owners_config(text: &str) -> Vec<&'static str> {
    let has = |s: &str| text.contains(s);
    [
        (has(concat!("CARGO_BIN_", "EXE_job")), "names the binary itself: use common::job(dir), common::job_in_home(home) or common::job_path()"),
        (has(r#"env_remove("JOB_CONFIG")"#) || has(r#"starts_with("JOB_")"#), "removes JOB_CONFIG, which undoes the config tests/common set"),
        (has("Command::new(common::job_path") || has("Command::new(job_path"), "spawns job_path() bare: use common::job or common::isolated"),
        (has("env_clear") && has(r#"var("HOME")"#), "clears the environment (JOB_CONFIG too) and hands on the owner's HOME"),
    ]
    .into_iter()
    .filter_map(|(hit, why)| hit.then_some(why))
    .collect()
}

/// A test result must not depend on the owner's config: on one PC its `sealed_rule` and `mem_cap` failed nine tests.
#[test]
fn every_test_runs_the_binary_on_a_config_of_its_own() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut bad = vec![];
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("lint.rs") {
            bad.extend(reaches_the_owners_config(&std::fs::read_to_string(&p).unwrap()).into_iter().map(|why| format!("{}: {why}", p.file_name().unwrap().to_string_lossy())));
        }
    }
    bad.sort();
    assert!(bad.is_empty(), "tests that can read the owner's config.toml:\n{}", bad.join("\n"));
}

#[test]
fn the_config_scan_catches_each_way_in() {
    let exe = concat!("env!(\"CARGO_BIN_", "EXE_job\")");
    // the form tests/posix_cli.rs had when it failed under the owner's config
    let old = format!("let mut c = Command::new({exe});\nc.env(\"HOME\", std::env::var(\"HOME\").unwrap());\n");
    for text in [
        old.as_str(),
        "common::job(&d).env_remove(\"JOB_CONFIG\");",
        "if k.starts_with(\"JOB_\") { c.env_remove(k); }",
        "Command::new(common::job_path()).arg(\"ls\")",
        "common::job(&d).env_clear().env(\"HOME\", std::env::var(\"HOME\").unwrap())",
    ] {
        assert!(!reaches_the_owners_config(text).is_empty(), "accepted: {text}");
    }
    assert!(reaches_the_owners_config("common::job(&d).arg(\"ls\"); common::job_in_home(&h).env_clear(); Posix::new(common::job_path())").is_empty());
}

/// The first argument of the call that starts at `open` (the index just past its `(`), without a leading `&`.
fn first_arg(line: &str, open: usize) -> &str {
    let mut depth = 0;
    for (i, c) in line[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' | ',' if depth == 0 => return line[open..open + i].trim_start_matches('&'),
            ')' => depth -= 1,
            _ => {}
        }
    }
    line[open..].trim_start_matches('&')
}

/// Lines of `text` that make a file executable a few lines after this process wrote or copied it: running it can then fail with
/// "Text file busy" while another thread starts a process. `core::exe::write_exe` writes and sets the mode in one child.
fn writes_then_runs(text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let arg_of = |l: &str, calls: &[&str]| calls.iter().find_map(|c| l.find(c).map(|i| first_arg(l, i + c.len()).to_string()));
    (0..lines.len())
        .filter(|&i| {
            let l = lines[i];
            if !["from_mode(0o7", "from_mode(if "].iter().any(|m| l.contains(m)) {
                return false;
            }
            let Some(file) = arg_of(l, &["set_permissions("]) else { return false };
            // a copy's destination is its second argument, so the whole line is searched for it
            lines[i.saturating_sub(5)..i].iter().any(|w| arg_of(w, &["fs::write(", " put("]).as_deref() == Some(file.as_str()) || (w.contains("fs::copy(") && w.contains(&format!("&{file})"))))
        })
        .map(|i| i + 1)
        .collect()
}

#[test]
fn the_write_then_run_scan_catches_the_forms_that_flaked() {
    // the stand-ins of web::setup and tests/add_machine.rs, and the copy of tests/versions.rs, as they were when they failed
    let stub = "std::fs::write(&p, body).unwrap();\nstd::fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();";
    let each = "std::fs::write(bin.join(n), body).unwrap();\nstd::fs::set_permissions(bin.join(n), Permissions::from_mode(0o755)).unwrap();";
    let copy = "std::fs::copy(lean_build(), &to).unwrap();\nstd::fs::set_permissions(&to, Permissions::from_mode(0o700)).unwrap();";
    let folder = "std::fs::write(g.join(\"a.md\"), \"x\").unwrap();\nstd::fs::set_permissions(&g, Permissions::from_mode(0o755)).unwrap();";
    assert_eq!([stub, each, copy, folder].map(|t| writes_then_runs(t).len()), [1, 1, 1, 0]);
}

#[test]
fn a_file_that_is_run_is_written_by_write_exe() {
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            // exe.rs is the helper itself; versions.rs of the CLI retries a downloaded binary that is busy
            if p.extension().is_none_or(|x| x != "rs") || p.ends_with("core/exe.rs") || p.ends_with("cli/versions.rs") || p.ends_with("tests/lint.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            bad.extend(writes_then_runs(&text).into_iter().map(|n| format!("{}:{n}", p.display())));
        }
    }
    assert!(bad.is_empty(), "use core::exe::write_exe for a file that is then run: {bad:#?}");
}

/// A folder a test makes under the build folder's tmp stays there unless something removes it (26 Dec: 8 GB of them), so the
/// folder is had only through `common::tmp`, whose guard removes it.
#[test]
fn test_folders_under_the_build_tmp_are_had_only_through_the_guard() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let needle = concat!("CARGO_TARGET", "_TMPDIR"); // split so this file does not match itself
    let mut bad: Vec<String> = std::fs::read_dir(&tests)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs") && std::fs::read_to_string(p).unwrap().contains(needle))
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    bad.sort();
    assert!(bad.is_empty(), "{} test files use {needle} themselves (use common::tmp, which removes the folder): {bad:?}", bad.len());
}

#[test]
fn a_test_folder_goes_with_its_guard_and_stays_when_the_test_fails() {
    let a = common::tmp("lint-guard/a");
    let path = a.to_path_buf();
    std::fs::create_dir_all(path.join("deep/er")).unwrap();
    std::fs::write(path.join("deep/er/file"), "x").unwrap();
    drop(a);
    assert!(!path.exists() && !path.parent().unwrap().exists(), "{} and its emptied group folder are gone", path.display());
    let mut kept = std::path::PathBuf::new();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let b = common::tmp("lint-guard-failed/b");
        kept = b.to_path_buf();
        panic!("a failing test");
    }));
    assert!(failed.is_err());
    assert!(kept.is_dir(), "a failing test keeps its folder");
    // this test's own leftover: remove it and the two folders made for it
    std::fs::remove_dir(&kept).unwrap();
    std::fs::remove_dir(kept.parent().unwrap()).unwrap();
    std::fs::remove_dir(kept.parent().unwrap().parent().unwrap()).unwrap();
}

#[test]
fn a_folder_outside_the_checkout_has_no_file_of_it_above_and_goes_with_its_guard() {
    let a = common::tmp_outside_checkout("lint-outside/a");
    let path = a.to_path_buf();
    assert!(path.is_dir() && !path.starts_with(env!("CARGO_MANIFEST_DIR")), "{}", path.display());
    drop(a);
    let made = path.parent().unwrap().parent().unwrap();
    assert!(!made.exists() && made.parent().unwrap().is_dir(), "{} is gone, the folder it was made below stays", made.display());
}

/// Two tests cannot meet in a folder: the same name gives a new one, and no folder above it below the build tmp is shared
/// (macOS answers "Invalid argument" to a `mkdir` inside a folder another thread is removing).
#[test]
fn no_two_test_folders_share_a_path_or_a_parent() {
    let (a, same, other) = (common::tmp("lint-own/a"), common::tmp("lint-own/a"), common::tmp("lint-own/b"));
    assert!(a.is_dir() && same.is_dir(), "the second folder of a name does not remove the first");
    let parents: std::collections::HashSet<&Path> = [&a, &same, &other].into_iter().map(|t| t.parent().unwrap()).collect();
    assert_eq!(parents.len(), 3, "a parent is shared: {parents:?}");
    assert_eq!(a.file_name().unwrap(), "a", "the name given stays the folder's name");
}

#[test]
fn one_shared_test_folder_lasts_until_its_last_user_drops_it() {
    static SLOT: std::sync::Mutex<std::sync::Weak<common::Tmp>> = std::sync::Mutex::new(std::sync::Weak::new());
    let fill = |d: &Path| std::fs::write(d.join("made"), "x").unwrap();
    let one = common::shared_tmp(&SLOT, "lint-shared", fill);
    let two = common::shared_tmp(&SLOT, "lint-shared", |_| panic!("filled twice"));
    let first = one.to_path_buf();
    assert_eq!(first, two.to_path_buf());
    drop(one);
    assert!(first.join("made").is_file());
    drop(two);
    assert!(!first.exists());
    assert!(common::shared_tmp(&SLOT, "lint-shared", fill).join("made").is_file());
}

/// The parts of a tuple's inside, split at the commas that are not within brackets.
fn top_level(inside: &str) -> Vec<&str> {
    let (mut depth, mut from, mut parts) = (0i32, 0, vec![]);
    for (i, c) in inside.char_indices() {
        match c {
            '(' | '<' | '[' => depth += 1,
            ')' | '>' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(inside[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    parts.push(inside[from..].trim());
    parts
}

/// `let (app, _) = f()` drops the guard `f` returned at the end of that line, and the folder goes while `app` still uses it
/// (26 Dec: voice_guard made its folders again after they were removed, and left them).
#[test]
fn a_test_folder_guard_is_not_thrown_away_by_a_tuple_pattern() {
    let mut bad = vec![];
    for p in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "rs")) {
        let text = std::fs::read_to_string(&p).unwrap();
        // each function that returns a tuple with a guard: its call, and the guard's place in the tuple
        let guarded: Vec<(String, usize)> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("fn "))
            .filter_map(|l| {
                let (head, ret) = l.split_once("-> (")?;
                let at = top_level(ret.strip_suffix(") {")?).iter().position(|t| *t == "common::Tmp")?;
                Some((format!("= {}(", head.trim_start()[3..].split('(').next()?), at))
            })
            .collect();
        for (n, l) in text.lines().enumerate() {
            let Some((pattern, call)) = l.trim_start().strip_prefix("let (").and_then(|r| r.split_once(") ")) else { continue }; // fallback: not a tuple binding
            if guarded.iter().any(|(g, at)| call.starts_with(g.as_str()) && top_level(pattern).get(*at).is_none_or(|x| *x == "_" || *x == "..")) {
                bad.push(format!("{}:{}: {}", p.display(), n + 1, l.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "name the guard (`_dir`, not `_`): {bad:#?}");
}

/// The runs of quoted words of a line that are separated only by `,` or `|`: a list or a match pattern.
fn word_lists(line: &str) -> Vec<Vec<&str>> {
    let parts: Vec<&str> = line.split('"').collect();
    let mut out: Vec<Vec<&str>> = vec![];
    for i in (1..parts.len()).step_by(2) {
        match out.last_mut() {
            Some(l) if matches!(parts[i - 1].trim(), "," | "|") => l.push(parts[i]),
            _ => out.push(vec![parts[i]]),
        }
    }
    out
}

/// Which states are live is said once (`JobState::lane`, and `JOB_LANES` in the page, which a test holds equal to it). A copy
/// written out elsewhere misses the next state added (27 Dec 2026: four copies lacked `link-lost`).
#[test]
fn no_other_list_of_the_live_states_is_written_out() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![];
    let mut dirs = vec![root.join("src"), root.join("web")];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs" || x == "js" || x == "html") {
                files.push(p);
            }
        }
    }
    let mut found = vec![];
    for p in files {
        // record.rs is the home; facts.rs orders every state (its own test says none is missing)
        if p.ends_with("core/record.rs") || p.ends_with("cli/facts.rs") {
            continue;
        }
        for (n, line) in std::fs::read_to_string(&p).unwrap().lines().enumerate() {
            if line.starts_with("#[cfg(test)]") {
                break;
            }
            if word_lists(line).iter().any(|l| l.contains(&"running") && l.contains(&"queued")) {
                found.push(format!("{}:{}", p.strip_prefix(root).unwrap().display(), n + 1));
            }
        }
    }
    assert!(found.is_empty(), "lists of live states written out (use JobState::lane, or window.JOB_LANES in the page): {found:?}");
}

/// Paths a test's stand-in script or `Command` must not name: macOS has `sleep` only in /bin and `true`/`false` only in /usr/bin, so
/// a test that passes on Linux fails on the Mac CI, or passes there for the wrong reason (30 Dec 2026, `/usr/bin/sleep`).
const ONE_SYSTEM_PATHS: [&str; 5] = ["/usr/bin/sleep", "/usr/bin/true", "/usr/bin/false", "/bin/true", "/bin/false"];

/// The paths of `ONE_SYSTEM_PATHS` that `line` names (`/bin/true` inside `/usr/bin/true` is not a second one).
fn one_system_paths(line: &str) -> Vec<&'static str> {
    ONE_SYSTEM_PATHS.into_iter().filter(|p| line.match_indices(p).any(|(i, _)| !line[..i].ends_with("/usr"))).collect()
}

#[test]
fn no_test_names_a_tool_by_a_path_only_one_system_has() {
    assert_eq!(one_system_paths("exec /usr/bin/sleep 20"), ["/usr/bin/sleep"]);
    assert_eq!(one_system_paths(r#"PathBuf::from("/bin/true")"#), ["/bin/true"]);
    assert_eq!(one_system_paths("/usr/bin/true"), ["/usr/bin/true"]);
    assert!(one_system_paths("command -p sleep 20; /bin/sleep /bin/sh /usr/bin/env").is_empty());
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            if p.ends_with("tests/lint.rs") || p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            bad.extend(text.lines().enumerate().flat_map(|(n, l)| one_system_paths(l).into_iter().map(move |x| (n, x))).map(|(n, x)| format!("{}:{}: {x}", p.display(), n + 1)));
        }
    }
    assert!(bad.is_empty(), "no one path holds these tools on Linux and macOS alike: name the tool through PATH (`command -p sleep` in a script) or write a stand-in: {bad:#?}");
}

/// `text` with every comment and the inside of every string and character literal made blank; lines stay where they were.
fn code_only(text: &str) -> Vec<char> {
    let c: Vec<char> = text.chars().collect();
    let mut out = c.clone();
    let at = |i: usize| c.get(i).copied();
    let ident = |x: char| x.is_alphanumeric() || x == '_';
    let mut i = 0;
    while i < c.len() {
        let (from, end) = if c[i] == '/' && at(i + 1) == Some('/') {
            (i, (i..c.len()).find(|&j| c[j] == '\n').unwrap_or(c.len())) // fallback: a comment on the last line ends the file
        } else if c[i] == '/' && at(i + 1) == Some('*') {
            let (mut j, mut depth) = (i + 2, 1);
            while j < c.len() && depth > 0 {
                let pair = (c[j], at(j + 1));
                let step = if pair == ('*', Some('/')) || pair == ('/', Some('*')) { 2 } else { 1 };
                depth += if pair == ('*', Some('/')) { -1 } else if pair == ('/', Some('*')) { 1 } else { 0 };
                j += step;
            }
            (i, j)
        } else if c[i] == 'r' && matches!(at(i + 1), Some('"' | '#')) && (i == 0 || !ident(c[i - 1]) || c[i - 1] == 'b') {
            let hashes = (i + 1..c.len()).take_while(|&j| c[j] == '#').count();
            if at(i + 1 + hashes) != Some('"') {
                i += 1; // a raw identifier, `r#type`
                continue;
            }
            let body = i + 2 + hashes;
            let close = (body..c.len()).find(|&j| c[j] == '"' && (1..=hashes).all(|k| at(j + k) == Some('#'))).expect("a raw string ends");
            (body, close + 1 + hashes)
        } else if c[i] == '"' {
            let mut j = i + 1;
            while c[j] != '"' {
                j += if c[j] == '\\' { 2 } else { 1 };
            }
            (i + 1, j + 1)
        } else if c[i] == '\'' && at(i + 1) == Some('\\') {
            (i + 1, (i + 3..c.len()).find(|&j| c[j] == '\'').expect("a character literal ends") + 1)
        } else if c[i] == '\'' && at(i + 2) == Some('\'') {
            (i + 1, i + 3)
        } else {
            i += 1;
            continue;
        };
        out[from..end].iter_mut().filter(|x| **x != '\n').for_each(|x| *x = ' ');
        i = end;
    }
    out
}

/// Lines of `text` that compile a pattern each time they run: a `Regex::new` (or a builder's or set's) outside the brackets of a
/// `get_or_init(` or `LazyLock::new(`, with no `// compiles-each-call: <why>` of four words on its line or the line above.
fn compiles_each_call(text: &str) -> Vec<usize> {
    let code = code_only(text);
    let lines: Vec<&str> = text.lines().collect();
    let starts = |i: usize, what: &str| what.chars().enumerate().all(|(k, w)| code.get(i + k) == Some(&w));
    let noted = |n: usize| lines[n].split_once("// compiles-each-call: ").is_some_and(|(_, why)| why.split_whitespace().count() >= 4);
    // the bracket depth inside each initialiser that is open
    let (mut depth, mut line, mut once, mut out) = (0usize, 0usize, Vec::new(), vec![]);
    for i in 0..code.len() {
        match code[i] {
            '\n' => line += 1,
            '(' => {
                depth += 1;
                if ["get_or_init", "LazyLock::new"].iter().any(|w| i >= w.len() && starts(i - w.len(), w)) {
                    once.push(depth);
                }
            }
            ')' => {
                once.pop_if(|d| *d == depth);
                depth -= 1;
            }
            _ => {}
        }
        let compiles = ["Regex::new", "RegexBuilder::new", "RegexSet::new"].iter().any(|w| starts(i, w) && !code.get(i + w.len()).is_some_and(|x| x.is_alphanumeric() || *x == '_'));
        if compiles && once.is_empty() && !noted(line) && !(line > 0 && noted(line - 1)) {
            out.push(line + 1);
        }
    }
    out
}

#[test]
fn the_pattern_scan_tells_a_compile_per_call_from_a_compile_once() {
    for caught in [
        "fn f(s: &str) -> bool {\n    Regex::new(r\"^a\").expect(\"fixed\").is_match(s)\n}",
        "fn f() {\n    let r = regex::bytes::Regex::new(\"a\");\n}",
        "fn f(v: &[&str]) {\n    v.iter().map(|p| RegexBuilder::new(p));\n}",
        "fn f() {\n    static R: OnceLock<Regex> = OnceLock::new();\n    R.get_or_init(|| Regex::new(\"a\"));\n    Regex::new(\"b\");\n}",
        "fn f() {\n    // compiles-each-call: too short\n    Regex::new(\"a\");\n}",
    ] {
        assert_eq!(compiles_each_call(caught).len(), 1, "{caught}");
    }
    for passed in [
        "fn f() {\n    R.get_or_init(|| Regex::new(\"a)\").expect(\"fixed\"));\n}",
        "fn f() {\n    R.get_or_init(|| {\n        [Regex::new(r#\"\\(\"#), Regex::new(\"b\")]\n    });\n}",
        "static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(\"a\").expect(\"fixed\"));",
        "// Regex::new in a comment\nfn f<'a>(x: &'a str) -> char {\n    let _s = \"Regex::new(\";\n    '\"'\n}",
        "fn f(p: &str) {\n    // compiles-each-call: the pattern is the caller's\n    Regex::new(p);\n}",
    ] {
        assert_eq!(compiles_each_call(passed), Vec::<usize>::new(), "{passed}");
    }
}

/// A pattern compiled in a function that runs per record made one status build take a quarter of a second (31 Dec 2026).
#[test]
fn no_pattern_is_compiled_anew_at_each_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![root.join("src"), root.join("winhelp/src")];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let lines = compiles_each_call(&std::fs::read_to_string(&p).unwrap());
                bad.extend(lines.into_iter().map(|n| format!("{}:{n}", p.strip_prefix(root).unwrap().display())));
            }
        }
    }
    bad.sort();
    assert!(bad.is_empty(), "compile once (a OnceLock), or say why not with `// compiles-each-call: <why>`: {bad:#?}");
}

/// How the page and its offline copy name the first status request: web/index.html twice (the first lines' request and the first
/// poll's query) and web/sw.js once. `Err` when one is missing or they differ: the worker would then fetch an answer nobody takes.
/// Also `Err` when the worker's request lacks a header the server reads: not a viewer, and the mark of an opening page.
fn first_status_request(page: &str, worker: &str) -> Result<String, String> {
    let one = |text: &str, pattern: &str, what: &str| -> Result<String, String> {
        let re = regex::Regex::new(pattern).expect("fixed pattern"); // compiles-each-call: the pattern is the caller's
        let found: Vec<String> = re.captures_iter(text).map(|c| c[1].to_string()).collect();
        match found.as_slice() {
            [x] => Ok(x.clone()),
            _ => Err(format!("{what}: found {} times, want once", found.len())),
        }
    };
    let options = r#"\{ cache: "no-store", signal: AbortSignal\.timeout\(15000\) \}"#;
    let inline = one(page, &format!(r#"window\.__status0 = fetch\("([^"]*)", {options}\)"#), "the page's first request (no headers)")?;
    let query = one(page, r#"first \? "(\?[^"]*)" : """#, "the first poll's query")?;
    let path = one(page, r#"await fetch\(`(/api/[a-z]+)\$\{q\}`"#, "the poll's path")?;
    let early = one(worker, r#"const FIRST_STATUS = "([^"]*)";"#, "the worker's FIRST_STATUS")?;
    one(worker, r#"fetch\((FIRST_STATUS), \{ cache: "no-store", signal: AbortSignal\.timeout\(15000\), headers: \{ "X-Not-A-Viewer": "1", "X-Early-Status": "1" \} \}\)"#, "the worker's request (no header but X-Not-A-Viewer and X-Early-Status)")?;
    if inline != early || format!("{path}{query}") != early {
        return Err(format!("the page asks {inline} and then {path}{query}, the worker {early}"));
    }
    Ok(early)
}

#[test]
fn page_and_offline_copy_ask_for_the_same_first_status() {
    let read = |f: &str| std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("web").join(f)).unwrap();
    let (page, worker) = (read("index.html"), read("sw.js"));
    first_status_request(&page, &worker).unwrap();
    // each side drifting is caught: the worker's address and mark, the page's two, a header on the page's request
    for (p, w) in [
        (page.clone(), worker.replace("const FIRST_STATUS = \"/api/status?slim=1\"", "const FIRST_STATUS = \"/api/status?slim=2\"")),
        (page.replace("fetch(\"/api/status?slim=1\"", "fetch(\"/api/status?slim=1&x=1\""), worker.clone()),
        (page.replace("first ? \"?slim=1\"", "first ? \"?slim=1&x=1\""), worker.clone()),
        (page.replace("fetch(\"/api/status?slim=1\", { cache: \"no-store\",", "fetch(\"/api/status?slim=1\", { headers: { \"X-A\": \"1\" }, cache: \"no-store\","), worker.clone()),
        (page.clone(), worker.replace(", \"X-Early-Status\": \"1\"", "")),
    ] {
        assert!((&p, &w) != (&page, &worker), "a planted drift changed nothing");
        assert!(first_status_request(&p, &w).is_err());
    }
}

/// Bullet lines of a changelog that another bullet repeats: the same text, or the same text with more added (an auto-merge of an
/// edited line keeps both). Each is given once, by its 1-based line numbers.
fn repeated_bullets(text: &str) -> Vec<(usize, usize)> {
    let bullets: Vec<(usize, &str)> = text.lines().enumerate().map(|(n, l)| (n + 1, l.trim())).filter(|(_, l)| l.starts_with("- ")).collect();
    let mut found = vec![];
    for (i, (n, a)) in bullets.iter().enumerate() {
        for (m, b) in &bullets[i + 1..] {
            if a.starts_with(b) || b.starts_with(a) {
                found.push((*n, *m));
            }
        }
    }
    found
}

#[test]
fn a_doubled_changelog_bullet_is_found() {
    assert_eq!(repeated_bullets("- one thing.\n- another.\n  - one thing.\n"), vec![(1, 3)]);
    assert_eq!(repeated_bullets("- one thing.\n- another.\n- one thing. And more.\n"), vec![(1, 3)]);
    assert_eq!(repeated_bullets("- one thing.\n- one other thing.\n"), vec![]);
}

#[test]
fn the_changelog_holds_no_bullet_twice() {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("CHANGELOG.md")).unwrap();
    let found = repeated_bullets(&text);
    assert!(found.is_empty(), "CHANGELOG.md holds the same bullet twice, at these line pairs: {found:?}");
}

/// A read of a record's or a cgroup sample's `mem_peak`, which counts page cache: fit for display, not for sizing.
const MEM_PEAK_READ: &str = r#"(\b(f64|i64|u64|get|str|contains)\(\s*"mem_peak"|\["mem_peak"\]|\.mem_peak\b)"#;

/// The reads that are allowed: `(file under src/, part of the line, why)`. All else must ask `run::memcheck::mem_need`.
const MEM_PEAK_DISPLAY: [(&str, &str, &str); 5] = [
    ("cli/status.rs", r#"j.set("mem_peak", s.mem_peak"#, "the listing shows the peak"),
    ("cli/commands.rs", r#"j.f64("mem_peak")"#, "`job show` shows the peak"),
    ("run/exec.rs", "s.as_ref().and_then(|s| s.mem_peak)", "writes the record"),
    ("run/systemd.rs", "mem_peak: s.mem_peak", "copies the sample"),
    ("run/systemd.rs", "let live_peak = ", "the live peak, handed to the accessor"),
];

/// `line: text` of each `mem_peak` read of `text`, the file `file` under src/, above its tests, that the list does not allow.
fn unsized_peak_reads(file: &str, text: &str) -> Vec<String> {
    let read = regex::Regex::new(MEM_PEAK_READ).expect("fixed pattern"); // compiles-each-call: a test helper over few files
    text.lines()
        .take_while(|l| !l.starts_with("#[cfg(test)]"))
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//") && read.is_match(l))
        // the accessor's own read is the one line marked as such, in its own file
        .filter(|(_, l)| !(file == "run/memcheck.rs" && l.contains("// the accessor's read")))
        .filter(|(_, l)| !MEM_PEAK_DISPLAY.iter().any(|(f, part, _)| *f == file && l.contains(part)))
        .map(|(n, l)| format!("{file}:{}: {}", n + 1, l.trim()))
        .collect()
}

#[test]
fn mem_peak_is_read_for_display_only() {
    // the three sizing reads it was written for
    for planted in [r#"let peak = runs.iter().map(|j| j.f64("mem_peak"));"#, "let peak = stats(cg).and_then(|s| s.mem_peak);", r#"r["mem_peak"]"#] {
        assert_eq!(unsized_peak_reads("cli/register.rs", planted).len(), 1, "{planted}");
    }
    assert!(unsized_peak_reads("run/exec.rs", r#"r.set("mem_peak", mem_peak);"#).is_empty(), "a write is no read");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut dirs = vec![src.clone()];
    let mut bad = vec![];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let file = p.strip_prefix(&src).unwrap().to_string_lossy().into_owned();
                bad.extend(unsized_peak_reads(&file, &std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    bad.sort();
    assert!(bad.is_empty(), "`mem_peak` counts page cache: size with run::memcheck::mem_need, or list a display read above: {bad:#?}");
}

/// Fixed local tools a `Command::new` may name as it is.
const LOCAL_TOOLS: [&str; 20] = [r#""git""#, r#""sh""#, r#""bash""#, r#""python3""#, r#""sleep""#, r#""true""#, r#""nice""#, r#""journalctl""#, r#""systemctl""#, r#""tmux""#, r#""/bin/sh""#, r#""/bin/bash""#, r#""/bin/ps""#, r#""/usr/bin/env""#, r#""/usr/sbin/sysctl""#, r#""/usr/bin/vm_stat""#, r#""/usr/bin/unshare""#, "smi()", "crate::run::gpu::smi()", r#""no-such-program-xyz""#];

/// The other sites that do not call `core::testrun` inside the brackets: (file, argument, how many, why they may).
const KNOWN_SITES: [(&str, &str, usize, &str); 19] = [
    ("src/web/apps/supervise.rs", "found", 1, "the result of `program`"),
    ("src/web/agents_api.rs", "found", 1, "the result of `program`"),
    ("src/web/nudge.rs", "found", 1, "the result of `claude_program`"),
    ("src/run/progcheck.rs", "found", 1, "the result of `program_on`"),
    ("src/cli/install.rs", "found", 1, "the result of `program`"),
    ("src/web/vpn_view.rs", "job", 1, "this program, which supervises the helper checked above by `program`"),
    ("src/web/server.rs", r#"std::env::current_exe().expect("the test binary")"#, 1, "a unit test running its own binary"),
    ("src/cmdcard/rules.rs", r#"system("git")?"#, 1, "the system's git, reading a repository"),
    ("src/cmdcard/rules.rs", r#"system("ssh")?"#, 1, "`ssh -G` prints the configuration and connects to nothing"),
    ("src/cmdcard/run.rs", r#"rules::system("git")?"#, 1, "`testrun::git_push` on the line above"),
    ("src/core/userbus.rs", "program", 1, "systemctl, systemd-run and journalctl of this user"),
    ("src/core/loginenv.rs", "&shell", 1, "the user's login shell"),
    ("src/gocard/launch.rs", "&argv[0]", 2, "`no_session_under_test` on the line above"),
    ("src/run/exec.rs", "shell[0]", 1, "the job's /bin/bash"),
    ("src/agents/scan.rs", "&exe", 1, "the Windows tasklist, which only reads"),
    ("src/cli/versions.rs", "&helper", 1, "this program's own kept binary"),
    ("src/web/setup.rs", "&path", 1, "checked above by `claude_program` or `program`"),
    ("src/web/setup.rs", "&c", 1, "the result of `claude_program`"),
    ("src/web/setup.rs", "&ts", 2, "the result of `program`"),
];

/// The argument of every `Command::new(...)` in `code`, brackets matched.
fn command_args(code: &str) -> Vec<String> {
    let mut out = vec![];
    for (at, found) in code.match_indices("Command::new(") {
        let rest = &code[at + found.len()..];
        let mut depth = 1;
        let end = rest.char_indices().find(|(_, c)| {
            depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            depth == 0
        });
        out.push(rest[..end.expect("the bracket closes").0].trim().to_string());
    }
    out
}

/// The arguments that may start an outside program unasked: not through `core::testrun`, and not a fixed local tool.
fn unguarded(code: &str) -> Vec<String> {
    command_args(code).into_iter().filter(|a| !a.starts_with("crate::core::testrun::") && !LOCAL_TOOLS.contains(&a.as_str())).collect()
}

#[test]
fn every_command_in_the_source_asks_testrun_unless_it_is_a_fixed_local_tool_or_a_known_site() {
    assert_eq!(unguarded(r#"let c = Command::new("claude");"#), [r#""claude""#]);
    assert_eq!(unguarded("let renamed = tailscale(); Command::new(&renamed)"), ["&renamed"]);
    assert!(unguarded(r#"Command::new("git"); Command::new(crate::core::testrun::program(&x)?)"#).is_empty());
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut todo = vec![root.join("src")];
    let mut seen: std::collections::BTreeMap<(String, String), usize> = Default::default();
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("tests.rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                let code = text.split("#[cfg(test)]\nmod ").next().unwrap(); // a test's own commands are its stand-ins
                for a in unguarded(code) {
                    *seen.entry((p.strip_prefix(root).unwrap().display().to_string(), a)).or_default() += 1;
                }
            }
        }
    }
    for (file, arg, n, _why) in KNOWN_SITES {
        let key = (file.to_string(), arg.to_string());
        if seen.get(&key) == Some(&n) {
            seen.remove(&key);
        }
    }
    assert!(seen.is_empty(), "start these through core::testrun::program (or claude_program), or list the site in KNOWN_SITES with its reason: {seen:#?}");
}

/// A test names its stand-in by path or finds it on a PATH it sets: never one of these by its bare name.
#[test]
fn no_test_starts_an_outside_program_by_name() {
    let bare = regex::Regex::new(r#"(Command::new|isolated)\(\s*"([^"]*/)?(claude|tailscale|gh|ssh|scp|rsync|pixi|sudo)(\.exe)?""#).expect("fixed pattern"); // compiles-each-call: a test over few files
    assert!(bare.is_match(r#"Command::new("claude")"#));
    let mut hits = vec![];
    for e in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("tests/lint.rs") {
            let text = std::fs::read_to_string(&p).unwrap();
            hits.extend(text.lines().filter(|l| bare.is_match(l)).map(|l| format!("{}: {}", p.display(), l.trim())));
        }
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}
