//! Shadow mode (design section 4): the docs part writes nothing and runs no command that changes state. One test in its own process:
//! the shadow flag is process-wide and cannot be cleared.

mod common;

use job::cli::ctx::Ctx;
use job::core::state;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::App;
use std::path::Path;
use std::sync::Arc;

fn tree(dir: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out = vec![];
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                todo.push(e.path());
            }
            out.push((e.path().display().to_string(), m.len(), m.modified().unwrap()));
        }
    }
    out.sort();
    out
}

fn req(method: &str, target: &str, body: &str) -> Req {
    let headers = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    Req { method: method.into(), target: target.into(), headers, body: body.as_bytes().to_vec(), content_length: Some(body.len()), peer: None }
}

#[test]
fn in_shadow_mode_the_docs_part_changes_no_file_and_runs_no_check() {
    let root = common::tmp(format!("docs-shadow-{}", std::process::id()));
    let (state_dir, code) = (root.join("state"), root.join("code"));
    let a = code.join("alpha");
    std::fs::create_dir_all(a.join("plan")).unwrap();
    std::fs::create_dir_all(a.join(".workstation")).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(a.join("correspondence.md"), "# A\n\n## S\n<!-- session: s1 -->\nNow: one\n\n### Waiting on you\n\n- ask x\n").unwrap();
    // a check that would leave a mark if it ran
    let mark = root.join("check-ran");
    std::fs::write(a.join(".workstation/spec.toml"), format!("[[item]]\nid = \"c\"\ncheck = \"command\"\nrun = \"touch {}\"\n", mark.display())).unwrap();
    for (k, v) in [("JOBS_STATE", &state_dir), ("JOB_PROJECT_ROOTS", &code), ("JOBS_OPT", &root.join("opt")), ("JOB_CONFIG", &root.join("none.toml")), ("JOB_BACKUPS", &root.join("backups"))] {
        std::env::set_var(k, v);
    }
    std::env::remove_var("JOBS_WIN_CODE");
    // the picture check: a stand-in hooks folder whose module imports a sibling, as the real one does (Python would write a .pyc for it)
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("away.py"), "X = 1\n").unwrap();
    std::fs::write(hooks.join("correspondence_check.py"), "import os, sys\nsys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))\nimport away\ndef visual_problems(text, names):\n    open(os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'check-wrote'), 'w').write('x')\n    return []\n").unwrap();
    std::env::set_var("CORRESPONDENCE_HOOKS_DIR", &hooks);
    let app = Arc::new(App::new(Ctx::load().unwrap().without_support_check()));
    state::set_shadow();
    app.docs.load().unwrap();
    let before = tree(&root);

    // the reads work: the rows, the Waiting items, the chat step, the checklist scan (which never runs a check in shadow mode)
    let mut v = serde_json::Map::new();
    let rows = app.docs.add_status(&mut v, None, None).unwrap();
    let waiting = app.docs.waiting_list(&app.ctx, &v, &rows, &[], &[]).unwrap();
    v.insert("waiting".into(), serde_json::Value::Array(waiting));
    assert_eq!(v["plan_docs"][0]["name"], "alpha");
    assert_eq!(v["waiting"].as_array().unwrap().len(), 1);
    app.docs.step(&app.ctx, &serde_json::Map::new());
    assert_eq!(app.docs.chat().view("all", 0)["messages"].as_array().unwrap().len(), 2, "the chat reads the plan in memory");
    let t = std::thread::spawn({
        let app = Arc::clone(&app);
        move || app.docs.run_specs()
    });
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert!(!mark.exists(), "a spec check ran in shadow mode");
    assert_eq!(v["plan_docs"][0]["secs"].as_array().unwrap().len(), 3);
    // the picture check is a Python module with write access: it does not run in a preview, and the row says so
    assert!(!root.join("check-wrote").exists(), "the picture check ran in shadow mode");
    assert_eq!(v["plan_docs"][0]["visual_check"], "preview: not run");

    // every acting POST of the part is refused and writes nothing (the router refuses every POST of a preview server, stage 4)
    let id = v["waiting"][0]["id"].as_str().unwrap().to_string();
    for (target, body) in [(format!("/api/waiting/{id}/done"), "{}"), ("/api/plan-doc/alpha/seen".to_string(), "{\"keys\": {}}"), ("/api/projects/alpha/run".to_string(), "{}")] {
        let r = handle(&app, &req("POST", &target, body));
        assert_eq!((r.code, String::from_utf8_lossy(&r.body).into_owned()), (403, "preview: read only".to_string()), "{target}");
    }
    // a read through the route works
    let r = handle(&app, &req("GET", "/api/project-page?project=alpha", ""));
    assert_eq!(r.code, 200);
    assert_eq!(tree(&root), before, "a file or folder changed in shadow mode");
    assert!(!mark.exists());
    drop(t);
}
