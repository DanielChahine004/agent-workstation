//! End to end: `job serve` on an ephemeral port with a scratch state folder and a scratch project folder (the project docs part:
//! plans, Waiting items and their Done taps, the Seen tap, chat, project page, files, spec checklists).
//!
//! Safety: the port is chosen by the system (never 8765); state, projects and backups are under the crate's target folder; no job is
//! started; the only command a check runs is `echo` in the scratch project.

mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const SID: &str = "00000000-0000-4000-8000-0000000000a1";
const PLAN: &str = "# Alpha project\n\n## Alpha session\n<!-- session: 00000000-0000-4000-8000-0000000000a1 -->\nNow: checking the made-up widget against the made-up reference; one run left.\n\n### Widget error falls with more samples\n\n![widget](plan/widget.png)\n\nwidget.png: error against sample count, made-up numbers.\n\n### Waiting on you\n\n- Approve the made-up widget design.\n\n- [ ] Task one, made up.\n- [x] Task two, made up.\n  - done with a made-up note.\n";
const ITEM_APPROVE: &str = "c068e341c866"; // sha1("alpha\0<session>\0Approve the made-up widget design.")[:12], from job.py doc_waiting
const ITEM_TASK: &str = "a53add28db7e";

struct Fx {
    server: Child,
    port: u16,
    dir: common::Tmp,
}

impl Fx {
    fn new(name: &str) -> Fx {
        Fx::with(name, |_| vec![])
    }

    /// `setup` runs on the fixture folder before the server starts; the variables it returns replace the fixture's own.
    fn with(name: &str, setup: impl FnOnce(&Path) -> Vec<(&'static str, String)>) -> Fx {
        let dir = common::tmp(format!("docs/{name}"));
        let a = dir.join("code/alpha");
        std::fs::create_dir_all(a.join("plan")).unwrap();
        std::fs::create_dir_all(a.join(".workstation")).unwrap();
        std::fs::create_dir_all(a.join("data")).unwrap();
        std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
        // a folder under ~/opt with a plan and a `.git` folder is a project, and a job run in it shows that project; another is not
        let ended = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 60.0;
        for (n, plan) in [("tool", true), ("other", false)] {
            std::fs::create_dir_all(dir.join("opt").join(n).join("sub")).unwrap();
            if plan {
                std::fs::create_dir_all(dir.join("opt").join(n).join(".git")).unwrap();
                std::fs::write(dir.join("opt").join(n).join("correspondence.md"), "# Tool\n").unwrap();
            }
            let cwd = dir.join("opt").join(n).join("sub").display().to_string();
            let id = format!("0101-100000-aaa{}", if plan { 1 } else { 2 });
            std::fs::write(dir.join("state/jobs").join(format!("{id}.json")), json!({"id": id, "state": "stopped", "submitted": ended - 100.0, "ended": ended, "cwd": cwd, "name": "n", "cmd": "true"}).to_string()).unwrap();
        }
        std::fs::write(a.join("correspondence.md"), PLAN).unwrap();
        std::fs::write(a.join("plan/widget.png"), b"\x89PNG\r\n\x1a\nmade up").unwrap();
        std::fs::write(a.join("plan/metric.json"), r#"{"error": 3}"#).unwrap();
        std::fs::write(a.join("notes.txt"), "made-up notes file\n").unwrap();
        // an .html file over the viewer's text limit (1,000,000 characters): it still opens as a page
        std::fs::write(a.join("deck.html"), format!("<!doctype html><title>Made-up deck</title><p>{}</p>", "x".repeat(1_100_000))).unwrap();
        std::fs::write(a.join("CLAUDE.md"), "## Objective\nObjective: Show the made-up widget.\nMeasures: error stays low; runs finish\n").unwrap();
        std::fs::write(
            a.join(".workstation/spec.toml"),
            "[project]\nname = \"alpha\"\ntitle = \"Alpha (made up)\"\n\n[[item]]\nid = \"widget-error\"\ncheck = \"metric\"\nfile = \"plan/metric.json\"\nkey = [\"error\"]\nop = \"<=\"\ntarget = 5\n\n[[item]]\nid = \"echo\"\ncheck = \"command\"\nrun = \"echo VALUE 7\"\n",
        )
        .unwrap();
        // a worktree (its `.git` is a file): its plan belongs to the main folder and is refused
        std::fs::create_dir_all(dir.join("code/beta")).unwrap();
        std::fs::write(dir.join("code/beta/.git"), "gitdir: /nonexistent\n").unwrap();
        std::fs::write(dir.join("code/beta/correspondence.md"), "# Beta\n").unwrap();
        let over = setup(&dir);
        let mut env: Vec<(&str, String)> = vec![
            ("JOBS_STATE", dir.join("state").display().to_string()),
            ("JOB_CONFIG", dir.join("config.toml").display().to_string()),
            ("JOB_PROJECT_ROOTS", dir.join("code").display().to_string()),
            ("JOBS_OPT", dir.join("opt").display().to_string()),
            ("JOB_BACKUPS", dir.join("backups").display().to_string()),
            ("JOBRS_TEST_UNITS", "1".into()),
        ];
        for (k, v) in over {
            env.retain(|(n, _)| *n != k);
            env.push((k, v));
        }
        let mut server = common::job(&dir).args(["serve", "--port", "0"]).envs(env).env_remove("JOBS_WIN_CODE").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, dir }
    }

    fn plan(&self) -> PathBuf {
        self.dir.join("code/alpha/correspondence.md")
    }

    /// `(status, headers lower-cased, body)` of one request with `Connection: close`.
    fn raw(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        if !headers.iter().any(|(k, _)| *k == "Host") {
            req += &format!("Host: 127.0.0.1:{}\r\n", self.port);
        }
        for (k, v) in headers {
            req += &format!("{k}: {v}\r\n");
        }
        s.write_all((req + "\r\n" + body).as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a response with headers");
        let head = String::from_utf8_lossy(&raw[..at]).into_owned();
        let mut lines = head.split("\r\n");
        let code = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let hs = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_lowercase(), v.to_string())).collect();
        (code, hs, raw[at + 4..].to_vec())
    }

    fn get(&self, path: &str) -> (u16, Value) {
        let (c, _, b) = self.raw("GET", path, &[], "");
        (c, serde_json::from_slice(&b).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&b).into_owned())))
    }

    fn post(&self, path: &str, body: &str) -> (u16, Value) {
        let (c, _, b) = self.raw("POST", path, &[("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json")], body);
        (c, serde_json::from_slice(&b).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&b).into_owned())))
    }

    fn status(&self, q: &str) -> Value {
        let (c, v) = self.get(&format!("/api/status{q}"));
        assert_eq!(c, 200, "{v}");
        v
    }

    /// Poll until `f` holds of the status, or fail with what was last seen.
    fn until(&self, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let s = self.status("");
            if f(&s) {
                return s;
            }
            assert!(t0.elapsed() < Duration::from_secs(40), "never saw: {what}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[test]
fn the_plan_the_waiting_items_the_chat_and_the_checklist_come_from_the_files() {
    if common::skip_without_systemd("the_plan_the_waiting_items_the_chat_and_the_checklist_come_from_the_files") {
        return;
    }
    let fx = Fx::new("blocks");
    let s = fx.until("the checklist is checked", |s| s["spec_projects"][0]["items"].as_array().is_some_and(|i| i.iter().all(|x| x["status"] != "pending")));
    // the plan of the project and the one under ~/opt, with the worktree left out
    let rows = s["plan_docs"].as_array().unwrap();
    assert_eq!(rows.iter().map(|r| r["name"].as_str().unwrap()).collect::<Vec<_>>(), ["alpha", "tool"]);
    let rows = &rows[..1];
    assert_eq!((rows[0]["name"].clone(), rows[0]["label"].clone(), rows[0]["error"].clone()), (json!("alpha"), json!("Alpha"), Value::Null));
    // a job run in a folder under ~/opt shows that folder as its project when the folder has a plan, else the last part of its folder
    let proj = |id: &str| s["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap()["project"].clone();
    assert_eq!((proj("0101-100000-aaa1"), proj("0101-100000-aaa2")), (json!("tool"), json!("sub")));
    assert_eq!(rows[0]["text"], PLAN);
    // expected from Python: hashlib.sha256(text.encode()).hexdigest()[:16]
    assert_eq!(rows[0]["ver"], "8f77f9faccb9c6be");
    assert_eq!(rows[0]["imgs"].as_object().unwrap().keys().collect::<Vec<_>>(), ["widget.png"]);
    assert_eq!(rows[0]["secs"].as_array().unwrap().len(), 4);
    // the two Waiting items, oldest first by (time, id); the checked `- [x]` one is not an item
    let w = s["waiting"].as_array().unwrap();
    let ids: Vec<&str> = w.iter().map(|x| x["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&ITEM_APPROVE) && ids.contains(&ITEM_TASK), "{ids:?}");
    assert_eq!(w[0]["session"], SID);
    assert_eq!(s["wait_pill"], false);
    // the checklist
    let p = &s["spec_projects"][0];
    assert_eq!((p["name"].clone(), p["counts"]["met"].clone()), (json!("alpha"), json!(2)));
    assert_eq!(p["items"][0]["value"], "3");
    assert_eq!(p["items"][1]["value"], "7");
    // the chat: the Now line, the picture and the two Waiting items
    let c = fx.get("/api/chat?thread=alpha&since=0").1;
    let kinds: Vec<&str> = c["messages"].as_array().unwrap().iter().map(|m| m["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "wait").count(), 2);
    assert!(kinds.contains(&"now") && kinds.contains(&"image"), "{kinds:?}");
    assert_eq!(c["labels"]["alpha"], "Alpha");
    assert_eq!(s["chat"]["seq"], c["seq"]);
    // the versions: a page that holds them gets neither block, and the slow parts leave with the unchanged `shave` version
    let again = fx.status(&format!("?pdv={}&phave={}", s["plan_docs_ver"].as_str().unwrap(), s["spec_projects_ver"].as_str().unwrap()));
    assert!(again.get("plan_docs").is_none() && again.get("spec_projects").is_none());
    assert_eq!(again["plan_docs_ver"], s["plan_docs_ver"]);
    // the slow parts of the whole server (sorted as Python): the docs part adds `wait_pill` and `waiting` to what the other parts keep
    let keys = again["slow_keys"].as_array().unwrap();
    assert!(keys.contains(&json!("wait_pill")) && keys.contains(&json!("waiting")), "{keys:?}");
    assert!(keys.windows(2).all(|w| w[0].as_str() < w[1].as_str()), "sorted: {keys:?}");
    // the slow parts may change between two requests on a busy machine (a new version, sent whole): ask again with the newest
    // version until it holds, then the held version leaves them out
    let mut ver = s["slow_ver"].as_str().unwrap().to_string();
    let mut held = None;
    for _ in 0..10 {
        let slow = fx.status(&format!("?shave={ver}"));
        let now = slow["slow_ver"].as_str().unwrap().to_string();
        if now == ver {
            held = Some(slow);
            break;
        }
        ver = now;
    }
    let slow = held.expect("the slow parts' version held for two requests in a row within 10 tries");
    assert!(slow.get("waiting").is_none() && slow.get("wait_pill").is_none());
}

#[test]
fn a_done_tap_removes_the_item_and_the_chat_marks_it_done_and_a_new_plan_edit_is_news() {
    if common::skip_without_systemd("a_done_tap_removes_the_item_and_the_chat_marks_it_done_and_a_new_plan_edit_is_news") {
        return;
    }
    let fx = Fx::new("done");
    fx.until("two items", |s| s["waiting"].as_array().is_some_and(|w| w.len() == 2));
    assert_eq!(fx.post(&format!("/api/waiting/{ITEM_TASK}/done"), "{}"), (200, json!({"ok": true})));
    let s = fx.until("one item left", |s| s["waiting"].as_array().is_some_and(|w| w.len() == 1));
    assert_eq!(s["waiting"][0]["id"], ITEM_APPROVE);
    assert_eq!(std::fs::read_to_string(fx.dir.join("state/waiting_done.json")).unwrap(), format!("{{\"ids\":[\"{ITEM_TASK}\"]}}"));
    // the item left the list, so the chat message for it reads done (a revision: same id, later seq)
    fx.until("the chat marks it done", |_| {
        let m = fx.get("/api/chat?thread=alpha").1;
        m["messages"].as_array().unwrap().iter().any(|x| x["text"] == "Task one, made up." && x["done"] == true)
    });
    // an edit of the Now line is a changed fact: a new look at the plan puts it in the chat
    let edited = PLAN.replace("one run left", "no run left");
    std::fs::write(fx.plan(), &edited).unwrap();
    fx.until("the new Now line in the chat", |_| {
        let m = fx.get("/api/chat?thread=alpha").1;
        m["messages"].as_array().unwrap().iter().any(|x| x["kind"] == "now" && x["text"].as_str().is_some_and(|t| t.ends_with("no run left.")))
    });
    // the edited plan has new sections: the page marks them, and the Seen tap clears the mark
    let s = fx.status("");
    let row = &s["plan_docs"][0];
    assert_eq!(row["text"], edited.as_str());
    let key = "Alpha project \u{203a} Alpha session";
    let sec = row["secs"].as_array().unwrap().iter().find(|x| x["key"] == key).unwrap().clone();
    // only the Now line changed, which is not news
    assert_eq!(sec["new"], false);
    let edited2 = edited.replace("made-up numbers.", "other numbers.");
    std::fs::write(fx.plan(), &edited2).unwrap();
    let t0 = Instant::now();
    let s = loop {
        let s = fx.status("");
        if s["plan_docs"][0]["text"] == edited2.as_str() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(300));
    };
    let secs = s["plan_docs"][0]["secs"].as_array().unwrap().clone();
    let pic = secs.iter().find(|x| x["key"].as_str().unwrap().ends_with("Widget error falls with more samples")).unwrap().clone();
    assert_eq!(pic["new"], true);
    assert!(!s["plan_docs"][0]["chg"].as_array().unwrap().is_empty());
    let keys = json!({"keys": {pic["key"].as_str().unwrap(): pic["h"]}});
    assert_eq!(fx.post("/api/plan-doc/alpha/seen", &keys.to_string()), (200, json!({"ok": true, "marked": 1})));
    let s = fx.status("");
    let pic2 = s["plan_docs"][0]["secs"].as_array().unwrap().iter().find(|x| x["key"] == pic["key"]).unwrap().clone();
    assert_eq!(pic2["new"], false);
    // the tracking files are what Python reads back
    let track: Value = serde_json::from_str(&std::fs::read_to_string(fx.dir.join("state/doc_track.json")).unwrap()).unwrap();
    assert!(track["alpha"]["secs"][key]["tt"].is_number());
}

#[test]
fn the_taps_answer_as_python_does_for_bad_input() {
    if common::skip_without_systemd("the_taps_answer_as_python_does_for_bad_input") {
        return;
    }
    let fx = Fx::new("taps");
    fx.until("a plan row", |s| s["plan_docs"].as_array().is_some_and(|r| !r.is_empty()));
    assert_eq!(fx.post("/api/plan-doc/alpha/seen", "{\"keys\": [1]}"), (400, json!("bad request")));
    assert_eq!(fx.post("/api/plan-doc/alpha/seen", "{\"keys\": {\"a\": 1}}"), (400, json!("bad request")));
    assert_eq!(fx.post("/api/plan-doc/alpha/seen", "nope"), (400, json!("bad json")));
    assert_eq!(fx.post("/api/plan-doc/nope/seen", "{\"all\": {}}"), (404, json!("no such project")));
    assert_eq!(fx.post("/api/plan-doc/beta/seen", "{\"all\": {}}"), (404, json!("no such project")), "a worktree has no plan of its own");
    assert_eq!(fx.post("/api/plan-doc/alpha/seen", &json!({"all": {}}).to_string()), (200, json!({"ok": true, "marked": 0})));
    assert_eq!(fx.post("/api/projects/nope/run", "{}"), (404, json!("no such project")));
    assert_eq!(fx.post("/api/projects/alpha/run", "{}").1["ok"], true);
    // the body limit: a seen body over 64 kB is refused before it is read
    let mut sock = TcpStream::connect(("127.0.0.1", fx.port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    sock.write_all(format!("POST /api/plan-doc/alpha/seen HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: 70000\r\n\r\n", fx.port).as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = sock.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 413 "), "{answer}");
    // the guards of every POST
    assert_eq!(fx.raw("POST", &format!("/api/waiting/{ITEM_TASK}/done"), &[], "{}").0, 403, "no page header");
    assert_eq!(fx.raw("POST", &format!("/api/waiting/{ITEM_TASK}/done"), &[("X-Requested-By", "jobs-dashboard"), ("Host", "evil.example")], "{}").0, 403, "foreign host");
    assert_eq!(fx.post("/api/waiting/ABCDEF012345/done", "{}").0, 404, "an id is 12 lower-case hex digits");
    assert_eq!(fx.get("/api/chat?since=x"), (400, json!("bad query")));
    assert_eq!(fx.get("/api/chat?since=+0_0").0, 200, "Python's int() reads +0_0");
}

#[test]
fn files_photos_and_the_project_page() {
    if common::skip_without_systemd("files_photos_and_the_project_page") {
        return;
    }
    let fx = Fx::new("files");
    fx.until("a plan row", |s| s["plan_docs"].as_array().is_some_and(|r| !r.is_empty()));
    let (c, h, b) = fx.raw("GET", "/api/plan-doc/alpha/plan/widget.png", &[], "");
    assert_eq!((c, b.len()), (200, 15));
    let hd = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!((hd("content-type").as_deref(), hd("cache-control").as_deref(), hd("x-content-type-options").as_deref()), (Some("image/png"), Some("private, max-age=60"), Some("nosniff")));
    assert_eq!(fx.get("/api/plan-doc/alpha/plan/nope.png").0, 404);
    assert_eq!(fx.get("/api/plan-doc/beta/plan/widget.png").0, 404);
    assert_eq!(fx.get("/api/plan-doc/alpha/plan/%2e%2e%2fnotes.txt").0, 404);
    let (c, h, b) = fx.raw("GET", "/api/plan-doc/alpha/file?path=notes.txt&dl=1", &[], "");
    assert_eq!((c, String::from_utf8_lossy(&b).into_owned()), (200, "made-up notes file\n".to_string()));
    assert!(h.iter().any(|(k, v)| k == "content-disposition" && v == "attachment; filename*=UTF-8''notes.txt"));
    assert!(h.iter().any(|(k, v)| k == "content-security-policy" && v.starts_with("sandbox;") && v.ends_with("frame-ancestors 'self'")));
    // a second dl value turns the download off (Python compares the whole list with ["1"])
    let (_, h2, _) = fx.raw("GET", "/api/plan-doc/alpha/file?path=notes.txt&dl=1&dl=1", &[], "");
    assert!(!h2.iter().any(|(k, _)| k == "content-disposition"));
    // page=1: an .html file is a sandboxed page, whatever its size; without it, the same file is sandboxed text
    let (c, h, b) = fx.raw("GET", "/api/plan-doc/alpha/file?path=deck.html&page=1", &[], "");
    let hv = |h: &[(String, String)], k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
    assert_eq!((c, b.len() > 1_100_000, hv(&h, "content-type")), (200, true, "text/html; charset=utf-8".to_string()));
    assert!(hv(&h, "content-security-policy").starts_with("sandbox allow-scripts;") && hv(&h, "content-security-policy").contains("connect-src 'none'"), "{h:?}");
    assert_eq!(hv(&h, "x-content-type-options"), "nosniff");
    let (_, h, _) = fx.raw("GET", "/api/plan-doc/alpha/file?path=deck.html", &[], "");
    assert!(hv(&h, "content-type").starts_with("text/plain") && hv(&h, "content-security-policy").starts_with("sandbox;"), "{h:?}");
    let (_, h, _) = fx.raw("GET", "/api/plan-doc/alpha/file?path=notes.txt&page=1", &[], "");
    assert!(hv(&h, "content-type").starts_with("text/plain"), "page=1 makes a page of an .html file only: {h:?}");
    assert_eq!(fx.get("/api/plan-doc/alpha/file?path=../beta/correspondence.md"), (403, json!("A path with \"..\" is not served.")));
    assert_eq!(fx.get("/api/plan-doc/alpha/file"), (403, json!("Give a path relative to this project's folder.")));
    assert_eq!(fx.get("/api/plan-doc/nope/file?path=notes.txt"), (404, json!("There is no such project.")));
    // the project page
    let (c, v) = fx.get("/api/project-page?project=alpha");
    assert_eq!(c, 200);
    assert_eq!((v["label"].clone(), v["has_page"].clone(), v["objective"]["objective"].clone()), (json!("Alpha"), json!(false), json!("Show the made-up widget.")));
    assert_eq!(v["measures"], json!(["error stays low", "runs finish"]));
    assert_eq!(v["measure_names"], json!(["Error stays low", "Runs finish"]));
    assert_eq!(v["now"][0]["text"], "checking the made-up widget against the made-up reference; one run left.");
    assert_eq!(v["waiting"].as_array().unwrap().len(), 2);
    assert_eq!(fx.get("/api/project-page?project=nope").0, 404);
    assert_eq!(fx.get("/api/project-page?project=beta").0, 404);
    // a page file: a result with its figure
    std::fs::write(fx.dir.join("code/alpha/plan/page.json"), r#"{"roadmap": [{"id": "a", "title": "T", "status": "now", "measure": 1}], "results": [{"measure": 1, "title": "R", "figure": "plan/widget.png", "caption": "one two"}]}"#).unwrap();
    let (_, v) = fx.get("/api/project-page?project=alpha");
    assert_eq!((v["has_page"].clone(), v["problems"].clone(), v["roadmap"][0]["status"].clone()), (json!(true), json!([]), json!("now")));
    let url = v["results"][0]["figure_url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/api/plan-doc/alpha/plan/widget.png?v="), "{url}");
    assert_eq!(fx.raw("GET", &url, &[], "").0, 200);
    // the row of the plan tells the page that it has a project page
    assert_eq!(fx.until("the page flag", |s| s["plan_docs"][0]["page"] == true)["plan_docs"][0]["page"], true);
    // a tree file gives the row its tree flag, and removing it takes the flag away
    assert!(fx.status("")["plan_docs"][0].get("tree").is_none());
    std::fs::write(fx.dir.join("code/alpha/plan/tree.jsonl"), "{}\n").unwrap();
    fx.until("the tree flag", |s| s["plan_docs"][0]["tree"] == true);
    assert!(fx.status("")["plan_docs"][0].get("tree_wait").is_none(), "no step waits");
    // steps that wait on the user, and not yet answered, are counted for the card's "waiting" pill
    std::fs::write(fx.dir.join("code/alpha/plan/tree.jsonl"), concat!(r#"{"id":"a","wait":"Say yes?"}"#, "\n", r#"{"id":"b","wait":"Pick one","reply":{"text":"x","at":"t"}}"#, "\n", r#"{"id":"c","wait":"And this?"}"#, "\n",
        r#"{"id":"d","state":"planned"}"#, "\n", r#"{"id":"e","state":"planned","ok":{"at":"t"}}"#, "\n", r#"{"id":"f","state":"planned","wait":"Which?"}"#, "\n", r#"{"id":"g","state":"open"}"#, "\n", r#"{"id":"h","state":"planned","reply":{"text":"x","at":"t"}}"#, "\n")).unwrap();
    // a and c wait for an answer, d for the Approve tap, f for both and counts once; the answered, commented, approved and open steps do not count
    let s = fx.until("four waiting steps", |s| s["plan_docs"][0]["tree_wait"] == 4);
    assert_eq!(s["plan_docs"][0]["tree_steps"], json!([{"id": "a", "q": "a", "ask": true}, {"id": "c", "q": "c", "ask": true}, {"id": "d", "q": "d", "ask": false, "decides": null, "rev": s["plan_docs"][0]["tree_steps"][2]["rev"], "batch": false}, {"id": "f", "q": "f", "ask": true}]));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    assert!((now - s["plan_docs"][0]["tree_t"].as_f64().unwrap()).abs() < 120.0, "the tree's edit time: {}", s["plan_docs"][0]["tree_t"]);
    std::fs::remove_file(fx.dir.join("code/alpha/plan/tree.jsonl")).unwrap();
    fx.until("no tree flag", |s| s["plan_docs"][0].get("tree").is_none());
}

/// Nothing keeps a tree from one build to the next: a tree changed on disk shows in the loop's card of a later status.
#[test]
fn a_tree_changed_between_two_builds_shows_on_the_loop_card() {
    let fx = Fx::with("loop_tree", |dir| {
        let a = std::fs::canonicalize(dir.join("code/alpha")).unwrap();
        let l = json!({"dir": a, "on": false, "since": 0.0, "until": 0.0, "passes": 40, "used": 0});
        std::fs::write(dir.join("state/loops.json"), json!({"projects": {"alpha": l}}).to_string()).unwrap();
        vec![]
    });
    let tree = fx.dir.join("code/alpha/plan/tree.jsonl");
    let good = json!({"id": "a", "parent": null, "state": "kept", "short": "Holds?", "title": "Holds", "result": "yes", "question": "Does it hold?"}).to_string() + "\n";
    std::fs::write(&tree, &good).unwrap();
    let card = |s: &Value| s["plan_docs"][0]["loop"].clone();
    fx.until("the loop's card", |s| card(s)["passes"] == 40);
    std::fs::write(&tree, "not a step\n").unwrap();
    fx.until("the card names the broken tree", |s| card(s)["error"].is_string());
    std::fs::write(&tree, &good).unwrap();
    fx.until("the card again", |s| card(s)["passes"] == 40);
}

#[test]
fn a_plan_that_cannot_be_read_is_a_row_with_its_error() {
    if common::skip_without_systemd("a_plan_that_cannot_be_read_is_a_row_with_its_error") {
        return;
    }
    let fx = Fx::new("errors");
    fx.until("a plan row", |s| s["plan_docs"].as_array().is_some_and(|r| !r.is_empty()));
    std::fs::write(fx.plan(), [0xffu8, 0xfe]).unwrap();
    let s = fx.until("the error row", |s| s["plan_docs"][0]["error"] == "correspondence.md is not UTF-8 text");
    assert_eq!((s["plan_docs"][0]["text"].clone(), s["plan_docs"][0]["ver"].clone()), (Value::Null, Value::Null));
    assert!(s["waiting"].as_array().unwrap().is_empty());
    std::fs::write(fx.plan(), vec![b'a'; 200_001]).unwrap();
    fx.until("the size error", |s| s["plan_docs"][0]["error"] == "correspondence.md is over 200,000 bytes, too big to show here");
}

/// Reads copies of the state files of a live Python workstation (`JOBS_STATE_PYTHON`, default `~/opt/jobs/state`; the originals are
/// only read, the copies are in the target folder). Run with `cargo test --test docs -- --ignored`.
#[test]
#[ignore = "needs the state folder of a Python workstation"]
fn the_state_files_python_wrote_load() {
    let src = std::env::var("JOBS_STATE_PYTHON").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").expect("HOME is set")).join("opt/jobs/state"));
    let dst = common::tmp("docs/pystate");
    std::fs::create_dir_all(&dst).unwrap();
    for f in ["doc_track.json", "chat.jsonl", "chat_facts.json", "waiting_done.json"] {
        std::fs::copy(src.join(f), dst.join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
    }
    let track = job::web::docs::track::DocTrack::load(&dst).expect("doc_track.json loads");
    assert!(!track.known().is_empty());
    let chat = job::web::docs::chat::Chat::load(&dst, job::core::when::now()).expect("chat files load");
    assert!(chat.view("all", 0)["messages"].as_array().is_some());
    let done = job::web::docs::track::WaitingDone::new(&dst);
    done.ids().expect("waiting_done.json loads");
}

#[test]
fn a_project_folder_that_cannot_be_looked_at_is_a_row_with_its_error_not_a_dead_status() {
    if common::skip_without_systemd("a_project_folder_that_cannot_be_looked_at_is_a_row_with_its_error_not_a_dead_status") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new("denied");
    let g = fx.dir.join("code/gamma");
    std::fs::create_dir_all(&g).unwrap();
    std::fs::write(g.join("correspondence.md"), "# G\n").unwrap();
    std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o000)).unwrap();
    let s = fx.until("the error row", |s| s["plan_docs"].as_array().is_some_and(|r| r.iter().any(|x| x["name"] == "gamma")));
    std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o755)).unwrap();
    let row = s["plan_docs"].as_array().unwrap().iter().find(|x| x["name"] == "gamma").unwrap().clone();
    assert_eq!((row["text"].clone(), row["secs"].clone()), (Value::Null, json!([])));
    let e = row["error"].as_str().unwrap();
    assert!(e.contains("can't be read") && e.contains("Permission denied"), "{e}");
    // the other project is still shown, and once the folder is readable again so is the plan
    assert!(s["plan_docs"].as_array().unwrap().iter().any(|x| x["name"] == "alpha" && x["error"].is_null()));
    fx.until("the plan of the folder", |s| s["plan_docs"].as_array().unwrap().iter().any(|x| x["name"] == "gamma" && x["text"] == "# G\n"));
}

fn row_of<'a>(s: &'a Value, name: &str) -> Option<&'a Value> {
    s["plan_docs"].as_array().unwrap().iter().find(|x| x["name"] == name)
}

#[test]
fn a_project_root_that_cannot_be_listed_is_a_row_with_its_error_and_the_other_roots_are_served() {
    if common::skip_without_systemd("a_project_root_that_cannot_be_listed_is_a_row_with_its_error_and_the_other_roots_are_served") {
        return;
    }
    // stage 5 merge review 2, item 1: one unlistable root made /api/status answer 500 and blanked the page
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::with("badroot", |dir| {
        let locked = dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        vec![("JOB_PROJECT_ROOTS", format!("{}:{}", dir.join("code").display(), locked.display()))]
    });
    let locked = fx.dir.join("locked");
    let s = fx.until("the error row", |s| row_of(s, &locked.display().to_string()).is_some());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = row_of(&s, &locked.display().to_string()).unwrap()["error"].as_str().unwrap();
    assert!(e.contains(&locked.display().to_string()) && e.contains("Permission denied"), "{e}");
    assert!(row_of(&s, "alpha").is_some_and(|r| r["error"].is_null()), "the other root is served");
}

#[test]
fn a_plan_that_is_a_folder_or_a_link_is_a_row_with_its_error() {
    if common::skip_without_systemd("a_plan_that_is_a_folder_or_a_link_is_a_row_with_its_error") {
        return;
    }
    // stage 5 merge review 2, item 6: such a project was skipped with no row
    let fx = Fx::with("notfile", |dir| {
        let c = dir.join("code");
        std::fs::create_dir_all(c.join("baddir/correspondence.md")).unwrap();
        std::fs::create_dir_all(c.join("badlink")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", c.join("badlink/correspondence.md")).unwrap();
        // a project under ~/opt with the same fault
        let t = dir.join("opt/optbad");
        std::fs::create_dir_all(t.join(".git")).unwrap();
        std::fs::create_dir_all(t.join("correspondence.md")).unwrap();
        vec![]
    });
    let s = fx.until("the rows", |s| ["baddir", "badlink", "optbad"].iter().all(|n| row_of(s, n).is_some()));
    for n in ["baddir", "badlink", "optbad"] {
        let e = row_of(&s, n).unwrap()["error"].as_str().unwrap();
        assert!(e.contains("correspondence.md is not a regular file"), "{n}: {e}");
    }
    assert!(row_of(&s, "alpha").is_some_and(|r| r["error"].is_null()));
}

#[test]
fn a_job_in_a_worktree_is_labelled_with_its_main_project_in_the_chat() {
    if common::skip_without_systemd("a_job_in_a_worktree_is_labelled_with_its_main_project_in_the_chat") {
        return;
    }
    // job.py `project_label` maps a worktree to its main project first: a job run in `code/beta`, a worktree of `alpha`, shows "Alpha"
    // (Python's answer for the same folders; `beta` alone would read "Beta"). `gamma` is no worktree and keeps its own name.
    let fx = Fx::with("chat_worktree", |dir| {
        std::fs::write(dir.join("code/beta/.git"), format!("gitdir: {}/code/alpha/.git/worktrees/beta\n", dir.display())).unwrap();
        std::fs::create_dir_all(dir.join("code/gamma")).unwrap();
        let ended = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 30.0;
        for (id, folder) in [("0101-110000-bbb1", "beta"), ("0101-110000-bbb2", "gamma")] {
            let cwd = dir.join("code").join(folder).display().to_string();
            std::fs::write(dir.join("state/jobs").join(format!("{id}.json")), json!({"id": id, "state": "done", "submitted": ended - 10.0, "ended": ended, "cwd": cwd, "name": "n", "cmd": "true", "session": SID, "why": "a made-up run"}).to_string()).unwrap();
        }
        vec![]
    });
    let seen = fx.until("both job messages", |_| {
        let c = fx.get("/api/chat?thread=all&since=0").1;
        c["messages"].as_array().is_some_and(|m| m.iter().filter(|x| x["kind"] == "job").count() == 2)
    });
    let _ = seen;
    let c = fx.get("/api/chat?thread=all&since=0").1;
    let projects: Vec<&str> = c["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == "job").map(|m| m["project"].as_str().unwrap()).collect();
    assert!(projects.contains(&"beta") && projects.contains(&"gamma"), "{projects:?}");
    assert_eq!((c["labels"]["beta"].clone(), c["labels"]["gamma"].clone()), (json!("Alpha"), json!("Gamma")));
}
