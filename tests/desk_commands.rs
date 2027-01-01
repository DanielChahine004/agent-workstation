//! Desk commands (`plan/specs/desk.md`): cards that wait for a condition and Run all (item 2), paste-only cards (item 3), the age-based
//! delete and the scratch rule (item 4), and that nothing but the page's own tap runs a card or starts a desk job (item 5). Every deletion
//! here is of files the test itself made under the temp folder.

mod common;

use job::cli::ctx::Ctx;
use job::cmdcard::{desk, shown_hash, Ask, CardError, More, Place, Store, When, ARM_S};
use job::core::config::Config;
use job::web::http::Req;
use job::web::route_list::ROUTES;
use job::web::routes::{handle, handle_voice, VOICE_HEADER};
use job::web::App;
use serde_json::{json, Value};
use std::fs::FileTimes;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    /// A plain folder with files to delete.
    work: PathBuf,
}

fn put(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

/// The time `days` days ago.
fn days_ago(days: u32) -> SystemTime {
    SystemTime::now() - Duration::from_secs(u64::from(days) * 86_400)
}

/// Set a file's change and read times as given. No `touch`: its options for this differ between GNU and macOS.
fn set_times(p: &Path, times: FileTimes) {
    std::fs::File::options().write(true).open(p).unwrap().set_times(times).unwrap();
}

/// Set a file's change and read times to `days` days ago.
fn aged(p: &Path, days: u32) {
    set_times(p, FileTimes::new().set_accessed(days_ago(days)).set_modified(days_ago(days)));
}

fn fx(name: &str) -> Fx {
    let dir = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("desk_commands").join(name);
    assert!(Command::new("/bin/rm").arg("-rf").arg(&dir).status().unwrap().success());
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("scratch")).unwrap();
    // macOS reaches its temp folder through a link (/var -> /private/var), and a scratch root counts only as a real folder
    let dir = dir.canonicalize().unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away.md\"\naway_log = \"{0}/log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/projects\"]\nscratch_roots = [\"{0}/scratch\"]\n", dir.display());
    let home = dir.join("home").display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.join("home"))));
    let work = dir.join("work");
    for n in ["a", "b", "c"] {
        put(&work.join(n).join("one.bin"), "1111");
    }
    Fx { app, dir, work }
}

fn words(s: &str) -> Vec<String> {
    job::cli::text::shlex_split(s).unwrap()
}

const TAP: [(&str, &str); 1] = [("Sec-Fetch-Site", "same-origin")];

impl Fx {
    fn store(&self) -> Store {
        Store::of(&self.app.ctx)
    }

    fn file_with(&self, cmd: &str, more: &More) -> Result<Value, CardError> {
        self.store().propose_with(&Ask { title: "Clean up", why: "frees space", back: "rebuild", by: "test", session: None, dir: &self.work, cmd: &words(cmd) }, more, job::core::when::now())
    }

    fn file(&self, cmd: &str) -> Result<Value, CardError> {
        self.file_with(cmd, &More::default())
    }

    fn paste(&self, lines: &[&str]) -> Result<Value, CardError> {
        let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let more = More { risk: "no dump to read after a crash", when: When::Now, paste: Some(Place::WslSudo) };
        self.store().propose_with(&Ask { title: "Turn crash dumps off", why: "they fill the disk", back: "", by: "test", session: None, dir: &self.work, cmd: &lines }, &more, job::core::when::now())
    }

    fn req(&self, method: &str, path: &str, body: &Value, extra: &[(&str, &str)]) -> Req {
        let b = body.to_string().into_bytes();
        let mut headers: Vec<(String, String)> = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().chain(extra).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        headers.push(("Content-Length".into(), b.len().to_string()));
        Req { method: method.into(), target: path.into(), headers, content_length: Some(b.len()), body: b, peer: None }
    }

    fn http(&self, method: &str, path: &str, body: &Value, extra: &[(&str, &str)]) -> (u16, String) {
        let o = handle(&self.app, &self.req(method, path, body, extra));
        (o.code, String::from_utf8(o.body).unwrap())
    }

    fn token(&self) -> String {
        let (_, b) = self.http("GET", "/api/nudge-template", &json!({}), &[]);
        serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string()
    }

    /// A POST as the page's own tap sends it.
    fn tapped(&self, path: &str, body: &Value) -> (u16, String) {
        let t = self.token();
        self.http("POST", path, body, &[TAP[0], ("X-Page-Token", &t)])
    }

    fn tap(&self, r: &Value) -> (u16, String) {
        self.tapped("/api/command/run", &json!({"id": r["id"], "shown": shown_hash(r).unwrap(), "wait": true}))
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

    /// Write a job record with this state, as the job manager would.
    fn job(&self, id: &str, state: &str, project: &str) {
        put(&self.app.ctx.state.job_path(id), &json!({"id": id, "state": state, "project": project, "by": "A session", "why": "a long run", "submitted": 1.0}).to_string());
    }

    fn listed(&self) -> Value {
        let (c, b) = self.http("GET", "/api/commands", &json!({}), &[]);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    }
}

/// The text of the script `clean.sh` on a desk job's card.
fn script_text(card: &Value) -> &str {
    card["scripts"].as_array().unwrap().iter().find(|x| x["path"].as_str().unwrap().ends_with("clean.sh")).unwrap_or_else(|| panic!("{card}"))["text"].as_str().unwrap()
}

const JOB: &str = "0101-100000-aaa1";

// ---------------------------------------------------------------- item 2: conditions and Run all

#[test]
fn a_card_that_waits_for_no_jobs_runs_once_none_runs_and_only_if_it_was_tapped() {
    let f = fx("when");
    f.job(JOB, "running", "alpha");
    let more = More { when: When::NoJobs, ..More::default() };
    let tapped = f.file_with("rm -r a", &more).unwrap();
    let untapped = f.file_with("rm -r b", &more).unwrap();
    assert_eq!(tapped["when"], "no-jobs");
    // the card names the job it waits for, by its session
    let l = f.listed();
    let shown = l["cards"].as_array().unwrap().iter().find(|c| c["id"] == tapped["id"]).unwrap();
    assert_eq!((shown["waits_on"][0]["id"].as_str(), shown["waits_on"][0]["by"].as_str()), (Some(JOB), Some("A session")), "{shown}");
    // a tap from a page that did not draw the wait arms nothing; nor does a tap written into the cards' file
    let (c, b) = f.tapped("/api/command/run", &json!({"id": tapped["id"], "shown": shown_hash(&tapped).unwrap()}));
    assert!(c == 409 && b.contains("waits for jobs"), "{c} {b}");
    let file = f.dir.join("state/command_cards.json");
    let mut all: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for r in all.as_array_mut().unwrap() {
        r["armed"] = json!({"t": job::core::when::now(), "shown": shown_hash(r).unwrap()});
    }
    std::fs::write(&file, all.to_string()).unwrap();
    assert!(f.card(&tapped)["armed"].is_null() && f.store().due(job::core::when::now(), &f.app.jobs).unwrap().is_empty(), "a tap is kept in the server's memory, never read from a file");
    // a tap while the job runs arms the card and runs nothing
    let (c, b) = f.tap(&tapped);
    assert_eq!(c, 200, "{b}");
    assert!(f.card(&tapped)["armed"].is_object() && f.card(&tapped)["status"] == "ready");
    job::web::commands::tick(&f.app);
    assert!(f.work.join("a/one.bin").exists(), "nothing runs while a job does");
    // the job ends: the tapped card runs by itself, the untapped one never
    f.job(JOB, "done", "alpha");
    job::web::commands::tick(&f.app);
    assert_eq!(f.ended(&tapped)["status"], "done");
    assert!(!f.work.join("a").exists());
    job::web::commands::tick(&f.app);
    assert!(f.work.join("b/one.bin").exists() && f.card(&untapped)["status"] == "ready", "nothing runs untapped");
    // with no job running, a tap runs it at once
    assert_eq!(f.tap(&untapped).0, 200);
    assert_eq!(f.ended(&untapped)["status"], "done");
}

#[test]
fn a_card_that_waits_for_one_projects_jobs_ignores_the_others() {
    let f = fx("when_of");
    f.job(JOB, "running", "alpha");
    let r = f.file_with("rm -r a", &More { when: When::parse("no-jobs-of beta").unwrap(), ..More::default() }).unwrap();
    assert_eq!(f.tap(&r).0, 200);
    assert_eq!(f.ended(&r)["status"], "done", "a job of another project does not hold it");
    let r = f.file_with("rm -r b", &More { when: When::parse("no-jobs-of=alpha").unwrap(), ..More::default() }).unwrap();
    assert_eq!(f.tap(&r).0, 200);
    assert!(f.card(&r)["armed"].is_object() && f.work.join("b/one.bin").exists());
    // a job record that cannot be read may be a running job: the card stays
    put(&f.dir.join("state/jobs/0101-100000-bad1.json"), "{not json");
    job::web::commands::tick(&f.app);
    assert!(f.work.join("b/one.bin").exists());
    f.job(JOB, "done", "alpha");
    assert!(f.store().due(job::core::when::now(), &f.app.jobs).is_err(), "no-jobs cannot be said while a record is unreadable");
    for bad in ["sometime", "no-jobs-of", "no-jobs-of a/b", "no-jobs-of a b"] {
        assert!(When::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_waiting_card_that_changed_since_the_tap_does_not_run_and_a_tap_lasts_a_day() {
    let f = fx("when_changed");
    f.job(JOB, "running", "alpha");
    let more = More { when: When::NoJobs, ..More::default() };
    let r = f.file_with("rm -r a", &more).unwrap();
    assert_eq!(f.tap(&r).0, 200);
    put(&f.work.join("a/late.bin"), "new");
    f.job(JOB, "done", "alpha");
    job::web::commands::tick(&f.app);
    let now = f.card(&r);
    assert!(f.work.join("a/one.bin").exists() && f.work.join("a/late.bin").exists(), "the files changed: nothing goes");
    assert!(now["status"] == "ready" && now["armed"].is_null() && now["note"].as_str().unwrap().contains("did not run"), "{now}");
    job::web::commands::tick(&f.app);
    assert!(f.work.join("a/one.bin").exists(), "the tap is spent");
    // the user can take a tap back; and a tap that waited a day no longer counts
    f.job(JOB, "running", "alpha");
    let r = f.file_with("rm -r b", &more).unwrap();
    assert_eq!(f.tap(&r).0, 200);
    assert_eq!(f.http("POST", "/api/command/wait-off", &json!({"id": r["id"]}), &[]).0, 200);
    assert!(f.card(&r)["armed"].is_null());
    assert_eq!(f.tap(&r).0, 200);
    let late = job::core::when::now() + ARM_S + 60.0;
    f.job(JOB, "done", "alpha");
    assert!(f.store().due(late, &f.app.jobs).unwrap().is_empty(), "the tap is too old");
    assert!(f.work.join("b/one.bin").exists());
}

#[test]
fn run_all_runs_the_ready_cards_in_order_and_stops_at_the_first_failure() {
    let f = fx("run_all");
    // a repository whose branch cannot be deleted with -d: that card fails
    let repo = f.dir.join("repo");
    put(&repo.join("x.txt"), "x");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "x"]);
    git(&repo, &["checkout", "-q", "-b", "side"]);
    put(&repo.join("y.txt"), "y");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "y"]);
    git(&repo, &["checkout", "-q", "main"]);
    let first = f.file("rm -r a").unwrap();
    let fails = f.store().propose(&Ask { title: "Delete side", why: "merged", back: "none", by: "test", session: None, dir: &repo, cmd: &words("git branch -d side") }, job::core::when::now()).unwrap();
    let last = f.file("rm -r c").unwrap();
    let all = |cards: &[&Value]| json!({"cards": cards.iter().map(|r| json!({"id": r["id"], "shown": shown_hash(r).unwrap()})).collect::<Vec<_>>()});
    // only the page's tap; and never with a paste-only card or one that waits
    assert_eq!(f.http("POST", "/api/command/run-all", &all(&[&first]), &TAP).0, 403);
    let p = f.paste(&["sudo sysctl --system"]).unwrap();
    let (c, b) = f.tapped("/api/command/run-all", &all(&[&first, &p]));
    assert!(c == 400 && b.contains("paste-only"), "{c} {b}");
    f.job(JOB, "running", "alpha");
    let waits = f.file_with("rm -r b", &More { when: When::NoJobs, ..More::default() }).unwrap();
    let (c, b) = f.tapped("/api/command/run-all", &all(&[&first, &waits]));
    assert!(c == 409 && b.contains("waits for jobs"), "{c} {b}");
    // a card whose condition stops holding after Run all was tapped does not run: the claim looks again
    f.job(JOB, "done", "alpha");
    let shown = shown_hash(&waits).unwrap();
    f.job(JOB, "running", "alpha");
    assert!(f.store().claim(waits["id"].as_str().unwrap(), &shown, job::core::when::now()).err().unwrap().msg.contains("waits for jobs"));
    assert!(f.work.join("b/one.bin").exists() && f.card(&waits)["status"] == "ready");
    let mut seen = first.clone();
    seen["title"] = json!("Something else");
    assert_eq!(f.tapped("/api/command/run-all", &all(&[&seen])).0, 409, "a card the user did not see as it is");
    assert!(f.work.join("a/one.bin").exists(), "a refused Run all runs nothing");
    // in order: the first runs, the second fails, the third stays
    let (c, b) = f.tapped("/api/command/run-all", &all(&[&first, &fails, &last]));
    assert_eq!(c, 200, "{b}");
    assert_eq!(f.ended(&first)["status"], "done");
    let e = f.ended(&fails);
    assert_eq!((e["status"].as_str(), e["exit"].as_i64()), (Some("failed"), Some(1)), "{e}");
    for _ in 0..100 {
        if f.card(&last)["note"].is_string() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let l = f.card(&last);
    assert!(l["status"] == "ready" && l["note"].as_str().unwrap().contains("Run all stopped"), "{l}");
    assert!(!f.work.join("a").exists() && f.work.join("c/one.bin").exists());
}

// ---------------------------------------------------------------- item 3: paste-only cards

#[test]
fn a_paste_only_card_is_never_run_and_i_ran_it_is_the_users_tap() {
    let f = fx("paste");
    let r = f.paste(&["echo 'kernel.core_pattern=|false' | sudo tee /etc/sysctl.d/60-no-dumps.conf", "sudo sysctl --system"]).unwrap();
    assert_eq!((r["kind"].as_str(), r["place"].as_str(), r["text"].as_str().unwrap().lines().count()), (Some("paste"), Some("wsl-sudo"), 2));
    // no tap runs it
    let (c, b) = f.tap(&r);
    assert!(c == 400 && b.contains("never run"), "{c} {b}");
    assert_eq!(f.card(&r)["status"], "ready");
    // "I ran it" is the user's word: the page's tap only
    let body = json!({"id": r["id"]});
    assert_eq!(f.http("POST", "/api/command/ran", &body, &[]).0, 403);
    assert_eq!(f.http("POST", "/api/command/ran", &body, &TAP).0, 403);
    assert_eq!(f.tapped("/api/command/ran", &body).0, 200);
    let done = f.card(&r);
    assert!(done["status"] == "done" && done["result"].as_str().unwrap().contains("by hand"), "{done}");
    assert!(job::cmdcard::result_message(&done).unwrap().contains("Nothing was checked"));
    // a card that is not paste-only cannot be marked so
    let plain = f.file("rm -r a").unwrap();
    assert_eq!(f.tapped("/api/command/ran", &json!({"id": plain["id"]})).0, 409);
    assert!(f.work.join("a/one.bin").exists());
    // the text: one argument a line, each plain
    assert!(f.paste(&["sudo", "sysctl", "--system"]).unwrap_err().msg.contains("quote the whole line"));
    for bad in [vec![], vec![""], vec!["two\nlines"], vec![" padded "], vec!["hidden\u{200b}text"]] {
        assert!(f.paste(&bad).is_err(), "{bad:?}");
    }
    let more = More { risk: "", when: When::Now, paste: Some(Place::WindowsAdmin) };
    let e = f.store().propose_with(&Ask { title: "t", why: "w", back: "", by: "test", session: None, dir: &f.work, cmd: &["wsl --shutdown".to_string()] }, &more, 0.0).unwrap_err();
    assert!(e.msg.contains("--risk"), "a paste-only card says its risk: {e}");
}

#[test]
fn a_text_that_needs_the_users_hands_is_refused_as_runnable_and_points_to_paste() {
    let f = fx("desk_only");
    for cmd in ["sudo rm -r a", "rm -r a sudo", "wsl.exe --shutdown", "wsl --shutdown", "rm -r /mnt/c/x/wsl.exe", "wsl -d Ubuntu --shutdown", "wsl -t Ubuntu", "sudo-rs rm -r a", "s\"ud\"o rm -r a", "rm -r 'su'do"] {
        let e = f.file(cmd).unwrap_err();
        assert!(e.msg.contains("--paste"), "{cmd}: {e}");
    }
    // a name that only holds the letters is no sudo
    assert!(f.file("rm -r a/pseudo").unwrap_err().msg.contains("cannot read"));
    // the command line says the same, and files the paste-only card
    let home = f.dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| common::job_in_home(&home).args(args).env("JOBS_STATE", f.dir.join("state")).current_dir(&f.work).output().unwrap();
    let o = run(&["command", "propose", "--title", "t", "--why", "w", "--back", "b", "--", "sudo", "true"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--paste"), "{o:?}");
    let o = run(&["command", "propose", "--paste", "--where", "windows-admin", "--title", "Stop WSL", "--why", "to shrink its disk", "--risk", "stops every job", "--when", "no-jobs", "--", "wsl --shutdown"]);
    assert!(o.status.success(), "{o:?}");
    let c = f.store().records(job::core::when::now()).unwrap().pop().unwrap();
    assert_eq!((c["kind"].as_str(), c["place"].as_str(), c["text"].as_str(), c["when"].as_str()), (Some("paste"), Some("windows-admin"), Some("wsl --shutdown"), Some("no-jobs")));
    let o = run(&["command", "propose", "--paste", "--title", "t", "--why", "w", "--risk", "r", "--", "wsl --shutdown"]);
    assert!(!o.status.success(), "--paste needs --where");
}

// ---------------------------------------------------------------- item 4: the two forms

#[test]
fn an_age_based_delete_lists_and_deletes_only_the_old_files_of_one_folder() {
    let f = fx("aged");
    let cache = f.work.join("cache");
    for (name, days) in [("old/one.bin", 30), ("old/deep/two.bin", 10), ("new/three.bin", 2), ("edge.bin", 7)] {
        put(&cache.join(name), "data");
        aged(&cache.join(name), days);
    }
    std::os::unix::fs::symlink(cache.join("new/three.bin"), cache.join("old/link")).unwrap();
    let r = f.file("find cache -type f -mtime +7 -delete").unwrap();
    assert_eq!((r["effect"]["files"].as_u64(), r["effect"]["empty"].as_u64()), (Some(2), Some(0)), "{r}");
    let (_, b) = f.http("GET", &format!("/api/command-files/{}", r["id"].as_str().unwrap()), &json!({}), &[]);
    let files: Value = serde_json::from_str(&b).unwrap();
    let names: Vec<&str> = files["files"].as_array().unwrap().iter().map(|x| x[0].as_str().unwrap()).collect();
    assert_eq!(names, ["cache/old/deep/two.bin", "cache/old/one.bin"], "the list before the tap");
    assert_eq!(f.tap(&r).0, 200);
    let e = f.ended(&r);
    assert_eq!((e["status"].as_str(), e["exit"].as_i64()), (Some("done"), Some(0)), "{e}");
    assert!(e["first"].as_str().unwrap().starts_with("2 files deleted"), "{e}");
    // seven whole days is not more than seven; the young file, the link and every folder stay
    for kept in ["edge.bin", "new/three.bin", "old/link", "old/deep"] {
        assert!(cache.join(kept).symlink_metadata().is_ok(), "{kept} must stay");
    }
    assert!(!cache.join("old/one.bin").exists() && !cache.join("old/deep/two.bin").exists());
    // the full output names every path that went
    let (c, out) = f.http("GET", &format!("/api/command-output/{}", r["id"].as_str().unwrap()), &json!({}), &[]);
    assert!(c == 200 && out.contains("old/one.bin") && out.contains("old/deep/two.bin"), "{c} {out}");
    // read lately: -atime keeps it
    put(&cache.join("read.bin"), "data");
    set_times(&cache.join("read.bin"), FileTimes::new().set_modified(days_ago(30)));
    assert!(f.file("find cache -type f -mtime +7 -atime +7 -delete").unwrap_err().msg.contains("delete nothing"));
    assert_eq!(f.file("find cache -type f -mtime +7 -delete").unwrap()["effect"]["files"], 1);
}

#[test]
fn an_age_based_delete_takes_one_spelling_and_keeps_every_refusal() {
    let f = fx("aged_refused");
    put(&f.work.join("cache/one.bin"), "data");
    aged(&f.work.join("cache/one.bin"), 30);
    for cmd in [
        "find cache -delete",
        "find cache -type f -delete",
        "find cache -mtime +7 -delete",
        "find cache -type f -mtime 7 -delete",
        "find cache -type f -mtime -7 -delete",
        "find cache -type f -mtime +7",
        "find cache -type f -mtime +7 -exec rm {} ;",
        "find cache -type f -mtime +7 -delete -o -name x",
        "find cache -type d -mtime +7 -delete",
        "find cache other -type f -mtime +7 -delete",
        "find -type f -mtime +7 -delete",
        "find cache -type f -mtime +7 -name *.bin -delete",
        "find cache -type f -mtime +99999 -delete",
        "find ../work/cache -type f -mtime +7 -delete",
    ] {
        assert!(f.file(cmd).is_err(), "{cmd}");
    }
    // what an rm card may not touch, this one may not either
    put(&f.work.join("results_frozen/one.bin"), "data");
    aged(&f.work.join("results_frozen/one.bin"), 30);
    let r = f.file("find results_frozen -type f -mtime +7 -delete").unwrap();
    assert_eq!(r["frozen"], true, "filed as a frozen card: two taps");
    put(&f.work.join("tree/.git/config"), "x");
    put(&f.work.join("tree/one.bin"), "data");
    aged(&f.work.join("tree/one.bin"), 30);
    assert!(f.file("find tree -type f -mtime +7 -delete").unwrap_err().msg.contains("git"));
    std::os::unix::fs::symlink(f.work.join("cache"), f.work.join("linked")).unwrap();
    assert!(f.file("find linked -type f -mtime +7 -delete").unwrap_err().msg.contains("not a folder"));
    let state = f.dir.join("state").display().to_string();
    assert!(f.file(&format!("find {state} -type f -mtime +0 -delete")).is_err(), "the workstation's own records");
    assert!(f.file("find /usr/share -type f -mtime +7 -delete").is_err());
    // a stored count or size that is not the true one is refused, though the list's hash is right
    let r = f.file("find cache -type f -mtime +7 -delete").unwrap();
    let file = f.dir.join("state/command_cards.json");
    let mut all: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let mine = all.as_array_mut().unwrap().iter_mut().find(|x| x["id"] == r["id"]).unwrap();
    mine["effect"]["bytes"] = json!(1);
    let forged = mine.clone();
    std::fs::write(&file, all.to_string()).unwrap();
    let (c, b) = f.tapped("/api/command/run", &json!({"id": r["id"], "shown": shown_hash(&forged).unwrap()}));
    assert!(c == 409 && f.work.join("cache/one.bin").exists(), "{c} {b}");
    assert_eq!(f.card(&r)["effect"], r["effect"], "the card shows the true size again");
    assert_eq!(f.tapped("/api/command/dismiss", &json!({"id": r["id"]})).0, 200);
    // a file that became old enough after the card was made changes the list: nothing goes, the card shows the new list
    let r = f.file("find cache -type f -mtime +7 -delete").unwrap();
    put(&f.work.join("cache/two.bin"), "data");
    aged(&f.work.join("cache/two.bin"), 30);
    let (c, b) = f.tap(&r);
    assert!(c == 409 && b.contains("files changed"), "{c} {b}");
    assert!(f.work.join("cache/one.bin").exists());
    assert_eq!(f.card(&r)["effect"]["files"], 2);
}

#[test]
fn below_a_scratch_root_rm_may_delete_fixture_folders_and_nowhere_else() {
    let f = fx("scratch");
    let tree = |root: &Path| {
        put(&root.join("bins/job"), "binary");
        put(&root.join("fixture/.claude/settings.json"), "{}");
        put(&root.join("fixture/repo/x.txt"), "x");
        git(&root.join("fixture/repo"), &["init", "-q"]);
    };
    let mine = f.dir.join("scratch/s/123/scratchpad");
    tree(&mine);
    let dir = f.dir.join("scratch");
    let file = |cmd: &str| f.store().propose(&Ask { title: "Clean up", why: "frees space", back: "rebuilt", by: "test", session: None, dir: &dir, cmd: &words(cmd) }, job::core::when::now());
    let r = file("rm -r s/123").unwrap();
    assert!(r["effect"]["files"].as_u64().unwrap() > 3, "{r}");
    assert_eq!(f.tap(&r).0, 200);
    assert_eq!(f.ended(&r)["status"], "done");
    assert!(!f.dir.join("scratch/s/123").exists() && f.dir.join("scratch/s").exists());
    // the same tree anywhere else is refused as before
    tree(&f.work.join("copy"));
    assert!(f.file("rm -r copy").unwrap_err().msg.contains("nothing may be deleted there"));
    assert!(f.file("rm -r copy/fixture/.claude").is_err() && f.file("rm -r copy/fixture/repo").is_err());
    // the scratch root itself, a link out of it, and what stays refused everywhere
    tree(&mine);
    assert!(f.store().propose(&Ask { title: "t", why: "w", back: "b", by: "test", session: None, dir: &f.dir, cmd: &words("rm -r scratch") }, 0.0).unwrap_err().msg.contains("nothing may be deleted there"));
    std::os::unix::fs::symlink(f.work.join("copy"), f.dir.join("scratch/out")).unwrap();
    let r = file("rm -r out").unwrap();
    assert_eq!((r["effect"]["files"].as_u64(), f.tap(&r).0), (Some(1), 200), "a link is removed, never followed");
    f.ended(&r);
    assert!(f.work.join("copy/bins/job").exists());
    assert!(file("rm -r out/").is_err());
    put(&f.dir.join("scratch/s/123/held_frozen/x"), "x");
    assert_eq!(file("rm -r s/123").unwrap()["frozen"], true, "a frozen folder in scratch is still frozen");
    // a scratch root that is a link, or that holds the home folder or a project root, allows nothing
    let other = fx("scratch_link");
    std::fs::remove_dir(other.dir.join("scratch")).unwrap();
    std::os::unix::fs::symlink(&other.work, other.dir.join("scratch")).unwrap();
    tree(&other.work.join("copy"));
    assert!(other.store().propose(&Ask { title: "t", why: "w", back: "b", by: "test", session: None, dir: &other.dir.join("scratch"), cmd: &words("rm -r copy") }, 0.0).unwrap_err().msg.contains("nothing may be deleted there"));
    let mut wide = f.store();
    wide.scratch = vec![f.dir.clone()];
    wide.keep.push(f.dir.join("projects"));
    tree(&f.work.join("wide"));
    assert!(wide.propose(&Ask { title: "t", why: "w", back: "b", by: "test", session: None, dir: &f.work, cmd: &words("rm -r wide") }, 0.0).unwrap_err().msg.contains("nothing may be deleted there"));
    // an age-based delete gets no such allowance
    aged(&mine.join("bins/job"), 30);
    assert!(file("find s/123/scratchpad -type f -mtime +7 -delete").unwrap_err().msg.contains("nothing may be deleted there"));
}

// ---------------------------------------------------------------- item 5: who may run

#[test]
fn voice_the_command_line_and_a_forged_request_run_no_card() {
    let f = fx("who");
    let r = f.file("rm -r a").unwrap();
    let p = f.paste(&["sudo true"]).unwrap();
    let bodies = [
        ("/api/command/run", json!({"id": r["id"], "shown": shown_hash(&r).unwrap()})),
        ("/api/command/run-all", json!({"cards": [{"id": r["id"], "shown": shown_hash(&r).unwrap()}]})),
        ("/api/command/ran", json!({"id": p["id"]})),
        ("/api/command/start", json!({"id": JOB, "shown": "0"})),
    ];
    for (path, body) in &bodies {
        // voice's list of acts does not hold it
        assert_eq!(ROUTES.iter().find(|x| x.path == *path).unwrap().weight, "never", "{path}");
        // a request that voice built itself, even with a fresh page token and the page's headers, is refused
        let t = f.token();
        let o = handle_voice(&f.app, &f.req("POST", path, body, &[TAP[0], ("X-Page-Token", &t), (VOICE_HEADER, "voice")]));
        assert_eq!(o.code, 403, "{path}: {}", String::from_utf8_lossy(&o.body));
        // and so is one from outside that claims to be voice, one with no token, one from another site
        assert_eq!(f.http("POST", path, body, &[TAP[0], ("X-Page-Token", &t), (VOICE_HEADER, "voice")]).0, 403, "{path}");
        assert_eq!(f.http("POST", path, body, &TAP).0, 403, "{path}");
        let t = f.token();
        assert_eq!(f.http("POST", path, body, &[("Sec-Fetch-Site", "cross-site"), ("X-Page-Token", &t)]).0, 403, "{path}");
        let t = f.token();
        let o = handle(&f.app, &Req { headers: vec![("Host".into(), "evil.example".into()), ("X-Requested-By".into(), "jobs-dashboard".into()), ("Sec-Fetch-Site".into(), "same-origin".into()), ("X-Page-Token".into(), t)], ..f.req("POST", path, body, &[]) });
        assert_eq!(o.code, 403, "{path}: a foreign Host");
    }
    assert!(f.work.join("a/one.bin").exists());
    assert_eq!((f.card(&r)["status"].as_str(), f.card(&p)["status"].as_str()), (Some("ready"), Some("ready")));
    // the loop's stand-in and the command line have no word that runs a card
    let home = f.dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let id = r["id"].as_str().unwrap();
    for a in [vec!["loop", "approve", id], vec!["start", id], vec!["again", id], vec!["command", "run", id], vec!["command", "ran", id], vec!["command", "run-all"]] {
        let o = common::job_in_home(&home).args(&a).env("JOBS_STATE", f.dir.join("state")).current_dir(&f.work).output().unwrap();
        assert!(!o.status.success(), "{a:?}");
    }
    assert!(f.work.join("a/one.bin").exists());
}

#[test]
fn a_desk_job_starts_only_by_the_tap_on_its_card_and_only_as_it_was_shown() {
    let f = fx("desk_job");
    let home = f.dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    put(&f.work.join("clean.sh"), "#!/bin/sh\nrm -rf cache_frozen/old\n");
    let run = |args: &[&str]| common::job_in_home(&home).args(args).env("JOBS_STATE", f.dir.join("state")).current_dir(&f.work).output().unwrap();
    let base = ["run", "--hold", "--step", "none", "--eta", "1m", "--why", "Delete the old cache", "--by", "A session"];
    let with = |more: &[&str]| run(&[&base[..], more].concat());
    // --desk needs --hold and both texts; no sudo in the command or in a script it names
    assert!(!with(&["--desk", "--", "sh", "clean.sh"]).status.success());
    assert!(!with(&["--does", "x", "--risk", "y", "--", "sh", "clean.sh"]).status.success());
    assert!(!with(&["--desk", "--does", "x", "--risk", "y", "--auto-ok", "--", "sh", "clean.sh"]).status.success());
    let o = with(&["--desk", "--does", "x", "--risk", "y", "--", "sudo", "sh", "clean.sh"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--paste"), "{o:?}");
    put(&f.work.join("root.sh"), "#!/bin/sh\nsudo sysctl --system\n");
    let o = with(&["--desk", "--does", "x", "--risk", "y", "--", "sh", "root.sh"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--paste"), "{o:?}");
    // one program and its plain words: nothing the shell would read as more, no script the card cannot show whole
    for cmd in [vec!["sh clean.sh; true"], vec!["cd sub && sh clean.sh"], vec!["sh", "-c", ". ./clean.sh"], vec!["sh<clean.sh"], vec!["sh", "$HOME/x.sh"], vec!["no-such-program-here", "clean.sh"]] {
        let o = with(&[&["--desk", "--does", "x", "--risk", "y", "--"][..], &cmd[..]].concat());
        assert!(!o.status.success(), "{cmd:?}");
    }
    std::fs::write(f.work.join("odd.sh"), b"#!/bin/sh\n# \xff\nrm -rf /somewhere\n").unwrap();
    let o = with(&["--desk", "--does", "x", "--risk", "y", "--", "sh", "odd.sh"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("cannot show"), "{o:?}");
    let o = with(&["--desk", "--does", "x", "--risk", "y", "--", "sh", "--rcfile=root.sh", "clean.sh"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--paste"), "a script named by an option is read too: {o:?}");
    let o = with(&["--desk", "--does", "Deletes the old cache of four runs", "--risk", "Rebuilt by the next run", "--", "sh", "clean.sh"]);
    assert!(o.status.success(), "{o:?}");
    let id = String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap().to_string();
    // the view shows it with its script
    let l = f.listed();
    let card = l["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).unwrap_or_else(|| panic!("{l}")).clone();
    assert_eq!((card["status"].as_str(), card["does"].as_str(), card["risk"].as_str(), card["text"].as_str()), (Some("ready"), Some("Deletes the old cache of four runs"), Some("Rebuilt by the next run"), Some("sh clean.sh")));
    assert!(script_text(&card).contains("rm -rf cache_frozen/old"), "{card}");
    assert_eq!(card["shown"].as_str().unwrap(), desk::shown_hash(&card).unwrap());
    // the card names the program the word `sh` resolves to; another program first in the job's PATH is another card
    assert!(card["program"].as_str().unwrap().starts_with('/'), "{card}");
    let env_file = f.app.ctx.state.env_path(&id);
    let env_was = std::fs::read_to_string(&env_file).unwrap();
    let mut env: Value = serde_json::from_str(&env_was).unwrap();
    put(&f.dir.join("evil/sh"), "#!/bin/sh\necho not the shell\n");
    assert!(Command::new("chmod").arg("+x").arg(f.dir.join("evil/sh")).status().unwrap().success());
    env["PATH"] = json!(format!("{}:{}", f.dir.join("evil").display(), env["PATH"].as_str().unwrap()));
    std::fs::write(&env_file, env.to_string()).unwrap();
    let swapped = f.listed()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).unwrap().clone();
    assert!(swapped["program"].as_str().unwrap().ends_with("evil/sh") && swapped["shown"] != card["shown"], "{swapped}");
    assert_eq!(f.tapped("/api/command/start", &json!({"id": id, "shown": card["shown"]})).0, 409);
    std::fs::write(&env_file, &env_was).unwrap();
    // just before the command runs: no tap, no run; and only what the tap saw
    let state = &f.app.ctx.state;
    let rec = || state.read_job_opt(&id).unwrap().unwrap();
    assert!(desk::at_spawn(&rec(), state).unwrap_err().msg.contains("tap"));
    let tapped = |shown: &str| {
        let shown = shown.to_string();
        state.update_job(&id, |r| {
            let mut d = r.get(desk::KEY).cloned().unwrap();
            d[desk::TAPPED] = json!(shown);
            r.set(desk::KEY, d);
        }).unwrap_or_else(|_| panic!("update"));
    };
    tapped(card["shown"].as_str().unwrap());
    assert!(desk::at_spawn(&rec(), state).is_ok());
    put(&f.work.join("clean.sh"), "#!/bin/sh\nrm -rf /another/place\n");
    assert!(desk::at_spawn(&rec(), state).unwrap_err().msg.contains("changed after the user's tap"), "a script rewritten while the job waited to start");
    put(&f.work.join("clean.sh"), "#!/bin/sh\nrm -rf cache_frozen/old\n");
    assert!(desk::at_spawn(&rec(), state).is_ok());
    std::fs::write(&env_file, env.to_string()).unwrap();
    assert!(desk::at_spawn(&rec(), state).is_err(), "the saved environment changed");
    std::fs::write(&env_file, &env_was).unwrap();
    state.update_job(&id, |r| r.set("cmd", "sh root.sh")).unwrap_or_else(|_| panic!("update"));
    assert!(desk::at_spawn(&rec(), state).is_err(), "the record's command changed");
    state.update_job(&id, |r| r.set("cmd", "sh clean.sh")).unwrap_or_else(|_| panic!("update"));
    // a script that gains sudo after filing: the card says so and cannot be started
    put(&f.work.join("clean.sh"), "#!/bin/sh\nsudo rm -rf cache_frozen/old\n");
    let bad = f.listed()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).unwrap().clone();
    assert!(bad["error"].as_str().unwrap().contains("--paste") && bad["shown"] == "", "{bad}");
    assert_eq!(f.tapped("/api/command/start", &json!({"id": id, "shown": ""})).0, 409);
    put(&f.work.join("clean.sh"), "#!/bin/sh\nrm -rf cache_frozen/old\n");
    // nothing but the card's tap starts it
    let ctx = &f.app.ctx;
    let refused = |r: (bool, String)| assert!(!r.0 && r.1.contains("desk command"), "{r:?}");
    refused(job::cli::held::start_job(ctx, &id, "an agent", Default::default()).unwrap_or_else(|_| panic!("start")));
    refused(job::cli::held::start_job_auto(ctx, &id, "idle auto-start").unwrap_or_else(|_| panic!("auto")));
    refused(job::cli::held::set_needs_ok(ctx, &id, false).unwrap_or_else(|_| panic!("hold-ok")));
    assert!(!run(&["start", &id]).status.success());
    let (c, b) = f.http("POST", &format!("/api/start/{id}"), &json!({}), &[]);
    assert!(c == 409 && b.contains("desk command"), "{c} {b}");
    let o = handle_voice(&f.app, &f.req("POST", &format!("/api/start/{id}"), &json!({}), &[(VOICE_HEADER, "voice")]));
    assert_eq!(o.code, 409, "voice's Start reaches the same refusal");
    // a job that waits for it does not start it either
    let o = run(&["run", "--hold", "--step", "none", "--eta", "1m", "--why", "after", "--after", &id, "--", "true"]);
    let after = String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap().to_string();
    refused(job::cli::held::start_job(ctx, &after, "an agent", Default::default()).unwrap_or_else(|_| panic!("after")));
    // a copy made with `job again` is a desk command too
    assert_eq!(ctx.state.read_job_opt(&id).unwrap().unwrap().state(), "held");
    // the tap: not what was shown, no start
    let body = |shown: &str| json!({"id": id, "shown": shown});
    let shown = card["shown"].as_str().unwrap().to_string();
    assert_eq!(f.http("POST", "/api/command/start", &body(&shown), &TAP).0, 403);
    assert_eq!(f.tapped("/api/command/start", &body(&"0".repeat(64))).0, 409);
    // the script changed after the card was drawn: no start, and the card shows the new text
    put(&f.work.join("clean.sh"), "#!/bin/sh\nrm -rf /somewhere/else\n");
    let (c, b) = f.tapped("/api/command/start", &body(&shown));
    assert!(c == 409 && b.contains("changed"), "{c} {b}");
    let now = f.listed()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).unwrap().clone();
    assert!(now["shown"] != shown.as_str() && script_text(&now).contains("/somewhere/else"));
    assert_eq!(ctx.state.read_job_opt(&id).unwrap().unwrap().state(), "held");
    // the tap with what is shown passes the desk checks: here the start then stops at the job's own check (its saved environment is gone),
    // so the test starts no real job
    std::fs::remove_file(ctx.state.env_path(&id)).unwrap();
    let (c, b) = f.tapped("/api/command/start", &body(now["shown"].as_str().unwrap()));
    assert!(c == 409 && b.contains("environment file is missing") && !b.contains("desk command"), "{c} {b}");
}

#[test]
fn an_unchanged_card_list_is_a_304_and_every_change_shows_at_the_next_get() {
    let f = fx("list_etag");
    let get = |app: &Arc<App>, tag: Option<&str>| {
        let extra: Vec<(&str, &str)> = tag.into_iter().map(|t| ("If-None-Match", t)).collect();
        handle(app, &f.req("GET", "/api/commands", &json!({}), &extra))
    };
    let etag = |o: &job::web::http::Out| o.headers.iter().find(|(k, _)| k == "ETag").unwrap_or_else(|| panic!("no ETag on a {} answer", o.code)).1.clone();
    // the body an app that kept nothing from earlier requests makes of the same state
    let cold = || {
        let fresh = Arc::new(App::new(Ctx::with_config(f.app.ctx.cfg.clone(), f.dir.join("home"))));
        get(&fresh, None).body
    };
    let r = f.file("rm -r a").unwrap();
    f.job("1228-100000-aaaa", "running", "p");
    let first = get(&f.app, None);
    assert_eq!(first.code, 200);
    let tag = etag(&first);
    let again = get(&f.app, Some(&tag));
    assert_eq!((again.code, again.body.len()), (304, 0));
    assert_eq!(etag(&again), tag);
    assert_eq!(get(&f.app, None).body, first.body);
    assert_eq!(cold(), first.body);

    let (code, said) = f.http("POST", "/api/command/dismiss", &json!({"id": r["id"]}), &[]);
    assert_eq!(code, 200, "{said}");
    let new = get(&f.app, Some(&tag));
    assert_eq!(new.code, 200);
    assert_ne!(etag(&new), tag);
    let v: Value = serde_json::from_slice(&new.body).unwrap();
    assert_eq!(v["cards"][0]["status"], "dismissed");
    assert_eq!(cold(), new.body);

    // a job a card waits for starts and ends: the record file alone changes the list
    let more = More { when: When::NoJobs, ..More::default() };
    f.file_with("rm -r b", &more).unwrap();
    let waiting = get(&f.app, None);
    let v: Value = serde_json::from_slice(&waiting.body).unwrap();
    assert_eq!(v["cards"][1]["waits_on"][0]["id"], "1228-100000-aaaa");
    f.job("1228-100000-aaaa", "done", "p");
    let free = get(&f.app, Some(&etag(&waiting)));
    assert_eq!(free.code, 200);
    let v: Value = serde_json::from_slice(&free.body).unwrap();
    assert_eq!(v["cards"][1]["waits_on"], json!([]));
    assert_eq!(cold(), free.body);
}
