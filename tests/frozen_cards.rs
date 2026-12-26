//! A command card that deletes inside a frozen folder: marked by the rules, listed with each folder's size, run only by two separate taps of
//! the page. Every deletion here is of files the test itself made under the temporary folder.

mod common;

use job::cli::ctx::Ctx;
use job::cmdcard::{shown_hash, Ask, CardError, More, Store, When};
use job::core::config::Config;
use job::web::http::Req;
use job::web::route_list::ROUTES;
use job::web::routes::{handle, handle_voice, VOICE_HEADER};
use job::web::App;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    work: PathBuf,
}

fn put(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn words(s: &str) -> Vec<String> {
    job::cli::text::shlex_split(s).unwrap()
}

fn fx(name: &str) -> Fx {
    let dir = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("frozen_cards").join(name);
    assert!(Command::new("/bin/rm").arg("-rf").arg(&dir).status().unwrap().success());
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let dir = dir.canonicalize().unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away.md\"\naway_log = \"{0}/log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/projects\"]\n", dir.display());
    let home = dir.join("home").display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.join("home"))));
    let work = dir.join("work");
    put(&work.join("run_frozen/a.bin"), "1111");
    put(&work.join("run_frozen/b.bin"), "222222");
    put(&work.join("plain/c.bin"), "3333");
    Fx { app, dir, work }
}

const PAGE: (&str, &str) = ("Sec-Fetch-Site", "same-origin");
const ARM: &str = "/api/command/arm";
const DELETE: &str = "/api/command/delete-frozen";
const RUN: &str = "/api/command/run";

impl Fx {
    fn store(&self) -> Store {
        Store::of(&self.app.ctx)
    }

    fn file_in(&self, dir: &Path, cmd: &str, when: When) -> Result<Value, CardError> {
        self.store().propose_with(&Ask { title: "Clean up", why: "frees space", back: "rerun", by: "test", session: None, dir, cmd: &words(cmd) }, &More { when, ..More::default() }, job::core::when::now())
    }

    fn file(&self, cmd: &str) -> Result<Value, CardError> {
        self.file_in(&self.work, cmd, When::Now)
    }

    fn req(&self, path: &str, method: &str, body: &Value, extra: &[(&str, &str)]) -> Req {
        let b = body.to_string().into_bytes();
        let mut headers: Vec<(String, String)> = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().chain(extra).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        headers.push(("Content-Length".into(), b.len().to_string()));
        Req { method: method.into(), target: path.into(), headers, content_length: Some(b.len()), body: b, peer: None }
    }

    fn http(&self, method: &str, path: &str, body: &Value, extra: &[(&str, &str)]) -> (u16, String) {
        let o = handle(&self.app, &self.req(path, method, body, extra));
        (o.code, String::from_utf8(o.body).unwrap())
    }

    fn token(&self) -> String {
        let (_, b) = self.http("GET", "/api/nudge-template", &json!({}), &[]);
        serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string()
    }

    /// A POST as the page's own tap sends it, for the card as it is now.
    fn tap(&self, path: &str, r: &Value) -> (u16, String) {
        let t = self.token();
        let now = self.card(r);
        self.http("POST", path, &json!({"id": r["id"], "shown": shown_hash(&now).unwrap()}), &[PAGE, ("X-Page-Token", &t)])
    }

    fn card(&self, r: &Value) -> Value {
        self.store().records(job::core::when::now()).unwrap().into_iter().find(|x| x["id"] == r["id"]).unwrap()
    }

    fn ended(&self, r: &Value) -> Value {
        for _ in 0..200 {
            let c = self.card(r);
            if !matches!(c["status"].as_str(), Some("running" | "ready")) {
                return c;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("not ended: {}", self.card(r));
    }

    fn there(&self) -> bool {
        self.work.join("run_frozen/a.bin").exists() && self.work.join("run_frozen/b.bin").exists()
    }

    fn folder(&self, p: &str, bytes: u64, files: u64) -> Value {
        json!({"path": self.work.join(p).display().to_string(), "bytes": bytes, "files": files})
    }
}

#[test]
fn a_delete_under_a_frozen_folder_is_filed_as_frozen_with_each_folder_and_its_size() {
    let f = fx("filed");
    let r = f.file("rm run_frozen/a.bin").unwrap();
    // the whole folder is measured, not only what goes: 4 + 6 bytes in 2 files
    assert_eq!((r["frozen"].as_bool(), &r["folders"], r["effect"]["files"].as_u64()), (Some(true), &json!([f.folder("run_frozen", 10, 2)]), Some(1)), "{r}");
    assert!(f.there(), "filing runs nothing");
    // two folders, one reached through a link, one below a folder that is not frozen
    put(&f.dir.join("deep/in/x_frozen/y"), "12345");
    std::os::unix::fs::symlink(f.dir.join("deep/in/x_frozen"), f.work.join("link")).unwrap();
    let r = f.file("rm link/y run_frozen/b.bin").unwrap();
    let deep = json!({"path": f.dir.join("deep/in/x_frozen").display().to_string(), "bytes": 5, "files": 1});
    assert_eq!(r["folders"], json!([deep, f.folder("run_frozen", 10, 2)]), "{r}");
    let r = f.file(&format!("rm -r {}/deep", f.dir.display())).unwrap();
    assert_eq!(r["folders"], json!([deep]));
    // the age-based form, and a command filed from inside the frozen folder
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9 * 86400);
    std::fs::File::options().write(true).open(f.work.join("run_frozen/a.bin")).unwrap().set_times(std::fs::FileTimes::new().set_modified(old)).unwrap();
    assert_eq!(f.file("find run_frozen -type f -mtime +7 -delete").unwrap()["frozen"], true);
    assert_eq!(f.file_in(&f.work.join("run_frozen"), "rm b.bin", When::Now).unwrap()["frozen"], true);
    let plain = f.file("rm -r plain").unwrap();
    assert!(plain.get("frozen").is_none() && plain.get("folders").is_none(), "a normal card has no such keys: {plain}");
}

#[test]
fn everything_else_the_rules_refuse_stays_refused_in_a_frozen_folder() {
    let f = fx("refused");
    for p in ["a_sealed/x", "a_frozen/b_sealed/x", "c_sealed/d_frozen/x", "e_frozen/.claude/hooks/x", "g_frozen/.git/x", "h_frozen/repo/HEAD", "h_frozen/repo/objects/x", "h_frozen/repo/refs/x", "i_frozen/ok", "i_frozen/j_sealed/x"] {
        put(&f.work.join(p), "x");
    }
    for (cmd, why) in [
        ("rm -r a_sealed", "sealed folder"),
        ("rm -r a_frozen", "sealed folder"),
        ("rm a_frozen/b_sealed/x", "sealed folder"),
        ("rm c_sealed/d_frozen/x", "sealed folder"),
        ("rm -r i_frozen", "sealed folder"),
        ("rm i_frozen/ok a_sealed/x", "sealed folder"),
        ("rm e_frozen/.claude/hooks/x", "Claude's own"),
        ("rm -r g_frozen", "git's own data"),
        ("rm -r h_frozen/repo", "git repository"),
    ] {
        let e = f.file(cmd).unwrap_err();
        assert!(e.msg.contains(why), "{cmd}: wanted {why}, got {e}");
    }
    let e = f.file_in(&f.work.join("c_sealed/d_frozen"), "rm x", When::Now).unwrap_err();
    assert!(e.msg.contains("sealed folder"), "{e}");
    let e = f.file_in(&f.work, "rm run_frozen/a.bin", When::NoJobs).unwrap_err();
    assert!(e.msg.contains("frozen"), "a frozen delete never waits to run by itself: {e}");
    assert!(f.store().records(job::core::when::now()).unwrap().is_empty());
}

#[test]
fn one_request_never_runs_a_frozen_card() {
    let f = fx("one");
    let r = f.file("rm -r run_frozen").unwrap();
    let t = |extra: Value| {
        let tok = f.token();
        let mut body = json!({"id": r["id"], "shown": shown_hash(&r).unwrap()});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        f.http("POST", RUN, &body, &[PAGE, ("X-Page-Token", &tok)])
    };
    for extra in [json!({}), json!({"wait": true}), json!({"armed": true, "frozen": false, "confirm": true})] {
        let (c, b) = t(extra.clone());
        assert!(c == 409 && b.contains("two taps"), "{extra}: {c} {b}");
    }
    let (c, b) = f.tap(DELETE, &r);
    assert!(c == 409 && b.contains("not armed"), "the second tap without the first: {c} {b}");
    let tok = f.token();
    let (c, b) = f.http("POST", "/api/command/run-all", &json!({"cards": [{"id": r["id"], "shown": shown_hash(&r).unwrap()}]}), &[PAGE, ("X-Page-Token", &tok)]);
    assert!(c == 409 && b.contains("frozen"), "{c} {b}");
    assert!(f.store().claim(r["id"].as_str().unwrap(), &shown_hash(&r).unwrap(), job::core::when::now()).is_err(), "the one-tap claim the waiting cards use");
    // arming runs nothing, the arm is not a wait for jobs, and the one-tap route still refuses
    let (c, b) = f.tap(ARM, &r);
    assert_eq!(c, 200, "{b}");
    job::web::commands::tick(&f.app);
    assert!(f.card(&r)["frozen_armed"].is_object(), "the tick leaves a frozen arm alone: {}", f.card(&r));
    assert_eq!(f.tap(RUN, &r).0, 409);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(f.there() && f.card(&r)["status"] == "ready", "{}", f.card(&r));
}

#[test]
fn two_taps_delete_the_files_and_only_once() {
    let f = fx("two");
    let r = f.file("rm -r run_frozen").unwrap();
    let before = job::core::when::now();
    assert_eq!(f.tap(ARM, &r).0, 200);
    let armed = f.card(&r);
    assert!(armed["frozen_armed"]["t"].as_f64().unwrap() >= before && armed["frozen_armed"]["until"].as_f64().unwrap() - armed["frozen_armed"]["t"].as_f64().unwrap() == 600.0, "{armed}");
    assert!(f.there());
    let (c, b) = f.tap(DELETE, &r);
    assert_eq!(c, 200, "{b}");
    assert_eq!(f.ended(&r)["status"], "done");
    assert!(!f.work.join("run_frozen").exists() && f.work.join("plain/c.bin").exists());
    assert_eq!(f.tap(DELETE, &r).0, 409);
}

#[test]
fn only_the_pages_tap_arms_or_deletes() {
    let f = fx("who");
    let r = f.file("rm -r run_frozen").unwrap();
    let body = json!({"id": r["id"], "shown": shown_hash(&r).unwrap()});
    let refused = |path: &str| {
        let t = f.token();
        for h in [vec![], vec![PAGE], vec![("X-Page-Token", t.as_str())], vec![("Sec-Fetch-Site", "cross-site"), ("X-Page-Token", t.as_str())], vec![PAGE, ("X-Page-Token", "forged")]] {
            assert_eq!(f.http("POST", path, &body, &h).0, 403, "{path} {h:?}");
        }
        // voice, as its own server code would call the route, with a live token; and a forged voice mark
        let h = [PAGE, ("X-Page-Token", t.as_str()), (VOICE_HEADER, "voice")];
        assert_eq!(handle_voice(&f.app, &f.req(path, "POST", &body, &h)).code, 403, "{path} by voice");
        assert_eq!(f.http("POST", path, &body, &h).0, 403, "{path} with a forged voice mark");
        assert_eq!(ROUTES.iter().find(|x| x.path == path).unwrap().weight, "never", "{path}");
    };
    refused(ARM);
    assert!(f.card(&r).get("frozen_armed").is_none(), "nothing above armed it");
    assert_eq!(f.tap(ARM, &r).0, 200);
    refused(DELETE);
    // one token is good for one request: the first tap's cannot send the second
    let t = f.token();
    let h = [PAGE, ("X-Page-Token", t.as_str())];
    assert_eq!(f.http("POST", ARM, &body, &h).0, 200);
    assert_eq!(f.http("POST", DELETE, &body, &h).0, 403);
    // no command line, loop stand-in's included
    let id = r["id"].as_str().unwrap();
    for a in [vec!["start", id], vec!["again", id], vec!["command", "arm", id], vec!["command", "run", id], vec!["command", "delete-frozen", id], vec!["loop", "approve", id]] {
        let o = common::job_in_home(&f.dir.join("home")).args(&a).env("JOBS_STATE", f.dir.join("state")).output().unwrap();
        assert!(!o.status.success(), "{a:?}");
    }
    assert!(f.there() && f.card(&r)["status"] == "ready");
}

#[test]
fn an_arm_is_taken_back_and_never_read_from_the_file() {
    let f = fx("back");
    let r = f.file("rm -r run_frozen").unwrap();
    assert_eq!(f.tap(ARM, &r).0, 200);
    assert_eq!(f.http("POST", "/api/command/wait-off", &json!({"id": r["id"]}), &[]).0, 200);
    assert!(f.card(&r).get("frozen_armed").is_none());
    assert_eq!(f.tap(DELETE, &r).0, 409);
    let p = f.dir.join("state/command_cards.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    v[0]["frozen_armed"] = json!({"t": job::core::when::now(), "until": job::core::when::now() + 600.0, "shown": shown_hash(&r).unwrap()});
    v[0]["status"] = json!("ready");
    std::fs::write(&p, v.to_string()).unwrap();
    assert!(f.card(&r).get("frozen_armed").is_none(), "{}", f.card(&r));
    assert_eq!(f.tap(DELETE, &r).0, 409);
    assert!(f.there());
}

#[test]
fn a_frozen_folder_that_grew_between_the_taps_refuses_the_run_and_the_card_says_why() {
    let f = fx("grew");
    let r = f.file("rm run_frozen/a.bin").unwrap();
    assert_eq!(f.tap(ARM, &r).0, 200);
    // the file to delete is untouched: only the folder around it grew
    put(&f.work.join("run_frozen/new.bin"), "4444");
    let (c, b) = f.tap(DELETE, &r);
    assert!(c == 409 && b.contains("frozen folder"), "{c} {b}");
    let now = f.card(&r);
    assert!(now["note"].as_str().unwrap().contains("frozen folder") && now.get("frozen_armed").is_none(), "{now}");
    assert_eq!(now["folders"], json!([f.folder("run_frozen", 14, 3)]), "it shows the new size");
    assert!(f.there());
    assert_eq!(f.tap(DELETE, &r).0, 409, "both taps are needed again");
    // a file that grew, at the first tap
    put(&f.work.join("run_frozen/new.bin"), "4444 and more");
    let (c, b) = f.tap(ARM, &r);
    assert!(c == 409 && b.contains("frozen folder"), "{c} {b}");
    assert!(f.card(&r).get("frozen_armed").is_none());
    // a folder that only shrank is no reason
    std::fs::remove_file(f.work.join("run_frozen/new.bin")).unwrap();
    assert_eq!(f.tap(ARM, &r).0, 200);
    assert_eq!(f.tap(DELETE, &r).0, 200);
    assert_eq!(f.ended(&r)["status"], "done");
    assert!(!f.work.join("run_frozen/a.bin").exists() && f.work.join("run_frozen/b.bin").exists());
}

#[test]
fn a_card_whose_record_hides_the_frozen_folder_runs_on_neither_route() {
    let f = fx("hidden");
    let r = f.file("rm -r run_frozen").unwrap();
    let p = f.dir.join("state/command_cards.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    let o = v[0].as_object_mut().unwrap();
    o.remove("frozen");
    o.remove("folders");
    std::fs::write(&p, v.to_string()).unwrap();
    let (c, b) = f.tap(RUN, &r);
    assert!(c == 409 && b.contains("frozen folder"), "{c} {b}");
    assert!(f.there());
    assert_eq!(f.card(&r)["frozen"], true, "the rules mark it again");
}

#[test]
fn a_normal_card_still_runs_on_one_tap_and_takes_no_arm() {
    let f = fx("normal");
    let r = f.file("rm -r plain").unwrap();
    assert_eq!(f.tap(ARM, &r).0, 409);
    assert_eq!(f.tap(DELETE, &r).0, 409);
    let (c, b) = f.tap(RUN, &r);
    assert_eq!(c, 200, "{b}");
    assert_eq!(f.ended(&r)["status"], "done");
    assert!(!f.work.join("plain").exists() && f.there());
}
