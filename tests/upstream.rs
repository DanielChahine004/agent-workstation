//! Stage 5, part E (upstream watch). Expected values come from outside the Rust code: `tests/fixtures/upstream/cases.json` is the
//! Python workstation's own answer to the same inputs (`make_expected.py`), and the CI classes and lines are those of
//! `~/opt/jobs/tests/test_ci_triage.py` on the logs fetched from GitHub on 17 Dec 2026 (`tests/fixtures/ci/`). No test calls GitHub,
//! Bugzilla, a ledger or a session: every fetcher is injected.

use job::web::upstream::ci::{self, CiJob, CiTriage, LogErr};
use job::web::upstream::courier::{Courier, Delivery};
use job::web::upstream::ghcli::GhApi;
use job::web::upstream::github::GitHub;
use job::web::upstream::ledger::exp_build_view;
use job::web::upstream::pr;
use job::web::upstream::watch::{self, HttpGet, UpstreamWatch};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn scratch(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("upstream").join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cases() -> Value {
    serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/upstream/cases.json")).unwrap()).unwrap()
}

fn log(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/ci/{name}.log", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

// ------------------------------------------------------------------------------------------------ CI triage

#[test]
fn spack_python_install_is_infrastructure() {
    // PR 2744 job 153942615918
    let (cls, line) = ci::classify(&log("spack_python"), Some("celeritas"));
    assert_eq!((cls.as_str(), line.as_str()), ("infrastructure", "==> Error: The following packages failed to install:"));
}

#[test]
fn apt_403_is_infrastructure() {
    // PR 2717 job 153933726087
    let (cls, line) = ci::classify(&log("apt403_a"), None);
    assert_eq!(cls, "infrastructure");
    assert!(line.contains("403  Forbidden"), "{line}");
}

#[test]
fn msvc_c4244_is_our_code() {
    // PR 2744 job 153899866046
    let (cls, line) = ci::classify(&log("msvc_c4244"), None);
    assert_eq!(cls, "our code");
    assert!(line.starts_with("FAILED: [code=2] test/celeritas/CMakeFiles/"), "{line}");
}

#[test]
fn unmatched_log_is_unknown_with_reason_and_empty_log_is_unknown() {
    assert_eq!(ci::classify(&log("nomatch_setup"), None), ("unknown".to_string(), "no pattern matched the log".to_string()));
    // PR 2717 job 153933726517: `--log-failed` printed nothing (the job was cancelled)
    assert_eq!(ci::classify(&log("apt403_b"), None), ("unknown".to_string(), "log empty".to_string()));
}

#[test]
fn own_package_failure_is_our_code_and_the_first_matching_line_decides() {
    assert_eq!(ci::classify(&log("spack_python").replace("python@3.14.5/", "celeritas@0.7.0/"), Some("celeritas")).0, "our code");
    assert_eq!(ci::classify("a.cc:3:1: error: x\nE: Failed to fetch y", None).0, "our code");
    assert_eq!(ci::classify("E: Failed to fetch y\na.cc:3:1: error: x", None).0, "infrastructure");
    assert_eq!(ci::classify(&format!("a.cc:3:1: error: {}", "x".repeat(500)), None).1.chars().count(), 200);
}

#[test]
fn every_pattern_names_where_it_was_seen_and_the_class_word_is_as_python() {
    assert!(ci::PATTERNS.iter().all(|p| !p.2.trim().is_empty() && (p.0 == "infrastructure" || p.0 == "our code")));
    let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(ci::push_text(&v(&["infrastructure", "infrastructure"])), "CI failing: infrastructure (2 jobs)");
    assert_eq!(ci::push_text(&v(&["our code"])), "CI failing: our code");
    assert_eq!(ci::push_text(&v(&["our code", "infrastructure"])), "CI failing: mixed");
    assert_eq!(ci::push_text(&v(&["unknown"])), "CI failing: unknown");
}

const SHA1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn item(repo: &str, number: i64, sha: &str, ci: &str) -> Value {
    json!({"repo": repo, "repo_label": "Celeritas", "number": number, "sha": sha, "ci": ci, "url": format!("https://github.com/{repo}/pull/{number}"),
           "title": "t", "status": "CI failing", "rank": 0, "reason": "ci_failing"})
}

fn it() -> Value {
    item("celeritas-project/celeritas", 2744, SHA1, "failing")
}

fn cijob(id: i64, name: &str, run: i64) -> CiJob {
    CiJob { id: json!(id), name: name.into(), url: format!("https://github.com/x/actions/runs/{run}/job/{id}"), actions: true, reason: None }
}

type Jobs = Arc<Mutex<std::collections::HashMap<String, Vec<CiJob>>>>;
type Logs = Arc<Mutex<std::collections::HashMap<i64, String>>>;
type Status = Arc<Mutex<(Delivery, String)>>;
type HttpFn = Box<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

struct Rig {
    dir: PathBuf,
    jobs: Jobs,
    logs: Logs,
    sent: Arc<Mutex<Vec<String>>>,
    status: Status,
    fetched: Arc<Mutex<Vec<i64>>>,
    logged: Arc<Mutex<Vec<String>>>,
    broken: Arc<Mutex<Option<i64>>>,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let jobs = std::collections::HashMap::from([
            (SHA1.to_string(), vec![cijob(11, "build-spack", 1), cijob(12, "build-fast / windows", 1)]),
            (SHA2.to_string(), vec![cijob(21, "build-spack", 2)]),
        ]);
        let logs = std::collections::HashMap::from([(11, log("spack_python")), (12, log("msvc_c4244")), (21, log("spack_python"))]);
        Rig {
            dir: scratch(name),
            jobs: Arc::new(Mutex::new(jobs)),
            logs: Arc::new(Mutex::new(logs)),
            sent: Arc::default(),
            status: Arc::new(Mutex::new((Delivery::Sent, String::new()))),
            fetched: Arc::default(),
            logged: Arc::default(),
            broken: Arc::default(),
        }
    }

    /// A new instance on the same state file (a restart).
    fn tri(&self) -> CiTriage {
        let (jobs, logs, fetched, broken) = (self.jobs.clone(), self.logs.clone(), self.fetched.clone(), self.broken.clone());
        let (sent, status, logged) = (self.sent.clone(), self.status.clone(), self.logged.clone());
        CiTriage::new(
            self.dir.join("ci_triage.json"),
            Box::new(move |_, sha| Ok(jobs.lock().unwrap().get(sha).cloned().unwrap_or_default())),
            Box::new(move |_, id| {
                let id = id.as_i64().unwrap();
                fetched.lock().unwrap().push(id);
                if *broken.lock().unwrap() == Some(id) {
                    return Err(LogErr::Broke("ValueError('boom')".into()));
                }
                match logs.lock().unwrap().get(&id) {
                    Some(t) => Ok(t.clone()),
                    None => Err(LogErr::Unavailable("HTTP 404: Not Found".into())),
                }
            }),
            Box::new(move |text| {
                sent.lock().unwrap().push(text.to_string());
                status.lock().unwrap().clone()
            }),
            Box::new(move |m| logged.lock().unwrap().push(m.to_string())),
        )
    }

    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    fn logged(&self) -> Vec<String> {
        self.logged.lock().unwrap().clone()
    }

    fn set_status(&self, d: Delivery) {
        *self.status.lock().unwrap() = (d, "why".into());
    }

    fn records(&self) -> Vec<Value> {
        self.tri().records().unwrap().values().cloned().collect()
    }
}

#[test]
fn one_message_per_pr_lists_each_job() {
    let r = Rig::new("ci_one");
    let out = r.tri().check(&[it()], "me");
    assert_eq!(Value::Object(out), json!({"celeritas-project/celeritas#2744": ["infrastructure", "our code"]}));
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    let m = &sent[0];
    assert!(m.contains("celeritas-project/celeritas PR 2744"));
    assert!(m.contains(&SHA1[..12]));
    assert!(m.contains("- build-spack: infrastructure: ==> Error: The following packages failed to install:"), "{m}");
    assert!(m.contains("- build-fast / windows: our code: FAILED:"), "{m}");
    assert!(m.contains("https://github.com/x/actions/runs/1/job/12"));
    assert!(m.ends_with("No reruns: the user's account lacks the admin rights a rerun needs. Post nothing upstream without the user's yes."));
}

#[test]
fn fires_once_per_pr_sha_job_across_polls_and_restarts() {
    let r = Rig::new("ci_once");
    for _ in 0..3 {
        r.tri().check(&[it()], "me");
    }
    assert_eq!(r.sent().len(), 1);
    assert_eq!(*r.fetched.lock().unwrap(), vec![11, 12], "each log fetched once");
}

#[test]
fn fires_again_for_a_new_sha_and_a_later_job_is_told_alone() {
    let r = Rig::new("ci_sha");
    r.tri().check(&[it()], "me");
    r.tri().check(&[item("celeritas-project/celeritas", 2744, SHA2, "failing")], "me");
    let sent = r.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains(&SHA2[..12]) && !sent[1].contains("build-fast"));
    // a job failing later on the same sha
    let r = Rig::new("ci_later");
    let full = r.jobs.lock().unwrap()[SHA1].clone();
    r.jobs.lock().unwrap().insert(SHA1.into(), full[..1].to_vec());
    r.tri().check(&[it()], "me");
    r.jobs.lock().unwrap().insert(SHA1.into(), full);
    r.tri().check(&[it()], "me");
    let sent = r.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("build-fast") && !sent[1].contains("build-spack"));
}

#[test]
fn no_message_for_the_users_own_repos_or_passing_ci() {
    let r = Rig::new("ci_own");
    let items = [item("me/alpha_g4", 1, SHA1, "failing"), item("ME/other", 2, SHA1, "failing"), item("c/c", 3, SHA1, "passing"), item("c/c", 4, SHA1, "running")];
    assert!(r.tri().check(&items, "me").is_empty());
    assert!(r.sent().is_empty());
}

#[test]
fn a_failed_delivery_is_retried_at_most_three_times() {
    let r = Rig::new("ci_retry");
    r.set_status(Delivery::Failed);
    for _ in 0..5 {
        r.tri().check(&[it()], "me");
    }
    assert_eq!(r.sent().len(), 3);
    assert!(r.logged().iter().any(|m| m.contains("delivery failed (why)")));
    assert!(r.logged().iter().any(|m| m.contains("giving up")));
    assert_eq!(*r.fetched.lock().unwrap(), vec![11, 12]);
    // a delivery that works on the second try stops the retries
    let r = Rig::new("ci_retry2");
    r.set_status(Delivery::Failed);
    r.tri().check(&[it()], "me");
    r.set_status(Delivery::Sent);
    r.tri().check(&[it()], "me");
    r.tri().check(&[it()], "me");
    assert_eq!(r.sent().len(), 2);
}

#[test]
fn an_unavailable_log_is_unknown_with_the_reason_and_a_pr_without_sha_is_logged() {
    let r = Rig::new("ci_unavail");
    r.logs.lock().unwrap().clear();
    r.jobs.lock().unwrap().get_mut(SHA1).unwrap().truncate(1);
    assert_eq!(Value::Object(r.tri().check(&[it()], "me")), json!({"celeritas-project/celeritas#2744": ["unknown"]}));
    assert!(r.sent()[0].contains("unknown: log not available: HTTP 404: Not Found"));
    let r = Rig::new("ci_nosha");
    let mut nosha = it();
    nosha["sha"] = json!("");
    assert!(r.tri().check(&[nosha], "me").is_empty());
    assert!(r.logged().iter().any(|m| m.contains("no head sha")));
}

fn many(n: usize, base: i64) -> Vec<CiJob> {
    (0..n as i64).map(|i| cijob(base + i, &format!("job{i}"), 1)).collect()
}

#[test]
fn sending_is_not_resent_unsent_is_retried_without_limit_failed_counts_a_try() {
    let r = Rig::new("ci_status");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(2, 100));
    r.logs.lock().unwrap().extend([(100, log("msvc_c4244")), (101, log("msvc_c4244"))]);
    r.set_status(Delivery::Sending);
    for _ in 0..4 {
        r.tri().check(&[it()], "me");
    }
    assert_eq!(r.sent().len(), 1);
    assert!(r.records().iter().all(|x| x["status"] == "sending" && x["tries"] == 0));
    let r = Rig::new("ci_unsent");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(1, 100));
    r.logs.lock().unwrap().insert(100, log("msvc_c4244"));
    r.set_status(Delivery::Unsent);
    for _ in 0..6 {
        r.tri().check(&[it()], "me");
    }
    assert_eq!(r.sent().len(), 6);
    assert_eq!(r.records()[0]["tries"], 0);
    r.set_status(Delivery::Sent);
    r.tri().check(&[it()], "me");
    r.tri().check(&[it()], "me");
    assert_eq!(r.sent().len(), 7);
    let r = Rig::new("ci_failed");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(1, 100));
    r.logs.lock().unwrap().insert(100, log("msvc_c4244"));
    r.set_status(Delivery::Failed);
    r.tri().check(&[it()], "me");
    assert_eq!(r.records()[0]["tries"], 1);
}

#[test]
fn all_failing_prs_of_one_poll_go_in_one_message_with_one_sign_off() {
    let r = Rig::new("ci_one_msg");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(1, 100));
    r.jobs.lock().unwrap().insert(SHA2.into(), many(1, 200));
    r.logs.lock().unwrap().extend([(100, log("msvc_c4244")), (200, log("msvc_c4244"))]);
    r.tri().check(&[item("celeritas-project/celeritas", 1, SHA1, "failing"), item("celeritas-project/celeritas", 2, SHA2, "failing")], "me");
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("PR 1,") && sent[0].contains("PR 2,"));
    assert_eq!(sent[0].matches("No reruns:").count(), 1);
}

#[test]
fn at_most_8_rows_per_pr_then_plus_n_more_and_the_message_stays_below_the_limit() {
    let r = Rig::new("ci_rows");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(12, 100));
    for i in 100..112 {
        r.logs.lock().unwrap().insert(i, log("msvc_c4244"));
    }
    r.tri().check(&[it()], "me");
    let m = &r.sent()[0];
    assert_eq!(m.matches("\n- job").count(), 8);
    assert!(m.contains("+4 more"));
    assert!(r.records().iter().all(|x| x["status"] == "sent"));
    // 39 pull requests: the message stays below 4000 characters, the PRs that do not fit wait for the next poll
    let items: Vec<Value> = (1..40).map(|n| item("celeritas-project/celeritas", n, SHA1, "failing")).collect();
    let r = Rig::new("ci_limit");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(12, 100));
    for i in 100..112 {
        r.logs.lock().unwrap().insert(i, log("msvc_c4244"));
    }
    r.tri().check(&items, "me");
    assert!(r.sent()[0].chars().count() < 4000);
    assert!(r.records().iter().any(|x| x["status"] == "unsent"));
}

#[test]
fn an_aggregator_job_is_left_out_and_a_broken_log_fetch_makes_one_job_unknown() {
    let r = Rig::new("ci_agg");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(2, 100));
    r.logs.lock().unwrap().extend([(100, log("msvc_c4244")), (101, "x\nError: Jobs did not succeed: build\n".into())]);
    let out = r.tri().check(&[it()], "me");
    assert_eq!(Value::Object(out), json!({"celeritas-project/celeritas#2744": ["our code"]}));
    assert!(!r.sent()[0].contains("job1:"));
    r.tri().check(&[it()], "me");
    assert_eq!(r.sent().len(), 1);
    let r = Rig::new("ci_broke");
    r.jobs.lock().unwrap().insert(SHA1.into(), many(2, 100));
    r.logs.lock().unwrap().extend([(100, log("msvc_c4244")), (101, log("msvc_c4244"))]);
    *r.broken.lock().unwrap() = Some(100);
    let out = r.tri().check(&[it()], "me");
    assert_eq!(Value::Object(out), json!({"celeritas-project/celeritas#2744": ["unknown", "our code"]}));
    assert!(r.sent()[0].contains("job0: unknown: log fetch broke: ValueError('boom')"));
}

#[test]
fn a_status_context_is_unknown_with_that_reason() {
    let r = Rig::new("ci_ctx");
    r.jobs.lock().unwrap().insert(SHA1.into(), vec![CiJob { id: json!("status:pre-commit.ci"), name: "pre-commit.ci".into(), url: "u".into(), actions: false, reason: Some("no log: status context".into()) }]);
    assert_eq!(Value::Object(r.tri().check(&[it()], "me")), json!({"celeritas-project/celeritas#2744": ["unknown"]}));
    assert!(r.sent()[0].contains("pre-commit.ci: unknown: no log: status context"));
    assert!(r.fetched.lock().unwrap().is_empty());
}

#[test]
fn check_holds_a_lock_one_check_at_a_time() {
    let dir = scratch("ci_lock");
    let live = Arc::new(Mutex::new((0, 0)));
    let l = live.clone();
    let tri = Arc::new(CiTriage::new(
        dir.join("l.json"),
        Box::new(|_, _| Ok(many(1, 100))),
        Box::new(|_, _| Ok(log("msvc_c4244"))),
        Box::new(move |_| {
            {
                let mut g = l.lock().unwrap();
                g.0 += 1;
                g.1 = g.1.max(g.0);
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            l.lock().unwrap().0 -= 1;
            (Delivery::Sent, String::new())
        }),
        Box::new(|_| {}),
    ));
    let ths: Vec<_> = (1..=3).map(|n| { let t = tri.clone(); std::thread::spawn(move || t.check(&[item("celeritas-project/celeritas", n, SHA1, "failing")], "me")) }).collect();
    for t in ths {
        t.join().unwrap();
    }
    assert_eq!(live.lock().unwrap().1, 1);
}

type JsonFn = Box<dyn Fn(&str) -> Result<Value, String> + Send + Sync>;
type ReadFn = Box<dyn Fn(&[String]) -> Result<String, String> + Send + Sync>;

struct FakeGh {
    graphql: JsonFn,
    read: ReadFn,
    rest: JsonFn,
}

impl FakeGh {
    fn none() -> FakeGh {
        FakeGh {
            graphql: Box::new(|q| Err(format!("unexpected GraphQL call: {q}"))),
            read: Box::new(|a| Err(format!("unexpected gh call: {a:?}"))),
            rest: Box::new(|p| Err(format!("unexpected REST call: {p}"))),
        }
    }
}

impl GhApi for FakeGh {
    fn graphql(&self, q: &str) -> Result<Value, String> {
        (self.graphql)(q)
    }
    fn rest_list(&self, p: &str) -> Result<Value, String> {
        (self.rest)(p)
    }
    fn read(&self, a: &[String]) -> Result<String, String> {
        (self.read)(a)
    }
}

#[test]
fn jobs_include_failing_status_contexts_as_unknown_rows() {
    let mut gh = FakeGh::none();
    gh.read = Box::new(|args| {
        let path = &args[3];
        if path.contains("check-runs") {
            return Ok(json!([{"id": 5, "name": "build", "html_url": "u5", "details_url": "https://github.com/o/r/actions/runs/1/job/5", "conclusion": "failure"},
                             {"id": 6, "name": "ok", "html_url": "u6", "details_url": "", "conclusion": "success"},
                             {"id": 7, "name": "slow", "html_url": "u7", "details_url": "https://github.com/o/r/actions/runs/1/job/7", "conclusion": "timed_out"},
                             {"id": 8, "name": "cancelled", "html_url": "u8", "details_url": "https://github.com/o/r/actions/runs/1/job/8", "conclusion": "cancelled"}]).to_string());
        }
        assert!(path.contains("/statuses"), "{path}");
        Ok(json!([{"context": "pre-commit.ci", "state": "failure", "target_url": "https://results.pre-commit.ci/x"},
                  {"context": "pre-commit.ci", "state": "pending", "target_url": "old"},
                  {"context": "lint", "state": "pending", "target_url": "p"},
                  {"context": "lint", "state": "failure", "target_url": "old-fail"},
                  {"context": "cov", "state": "success", "target_url": "c"}]).to_string())
    });
    let rows = ci::gh_ci_jobs(&gh, "o/r", &"a".repeat(40)).unwrap();
    assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.actions)).collect::<Vec<_>>(), vec![("build", true), ("slow", true), ("pre-commit.ci", false)]);
    assert_eq!(rows[2].reason.as_deref(), Some("no log: status context"));
    assert_eq!(rows[2].url, "https://results.pre-commit.ci/x");
    // an unexpected repository or sha is refused before any call
    assert!(ci::gh_ci_jobs(&FakeGh::none(), "o/r; rm", &"a".repeat(40)).unwrap_err().contains("refusing"));
    assert!(ci::gh_ci_jobs(&FakeGh::none(), "o/r", "zz").unwrap_err().contains("refusing"));
    assert!(matches!(ci::gh_ci_log(&FakeGh::none(), "o/r", &json!("status:x")), Err(LogErr::Unavailable(m)) if m.contains("refusing")));
}

#[test]
fn an_answer_of_gh_that_is_not_a_list_is_an_error_not_no_failed_jobs() {
    // Python main's gh_ci_jobs on the same answers (run by the reviewer): `null` raises TypeError, an object AttributeError, `\n`
    // JSONDecodeError; only the empty string reads as `[]` (`json.loads(out or "[]")`)
    let with = |answer: &'static str| {
        let mut gh = FakeGh::none();
        gh.read = Box::new(move |_| Ok(answer.to_string()));
        ci::gh_ci_jobs(&gh, "o/r", &"a".repeat(40))
    };
    for bad in ["null", "{\"message\":\"x\"}", "\n", "  ", "3", "\"x\""] {
        assert!(with(bad).is_err(), "{bad:?}");
    }
    assert!(with("null").unwrap_err().contains("null"));
    assert_eq!(with("").unwrap().len(), 0);
    assert_eq!(with("[]").unwrap().len(), 0);
}

// ------------------------------------------------------------------------------------------------ the pull-request rows

fn same(got: &Value, want: &Value, what: &str) {
    assert_eq!(got, want, "{what}\n got:  {}\n want: {}", serde_json::to_string(got).unwrap(), serde_json::to_string(want).unwrap());
}

#[test]
fn pr_items_equal_the_python_rows() {
    let c = cases();
    let now = c["now"].as_f64().unwrap();
    for case in c["pr_items"].as_array().unwrap() {
        let got = pr::pr_item(&case["pr"], case["me"].as_str().unwrap(), now, case["seen"].as_f64().unwrap());
        same(&got, &case["item"], case["name"].as_str().unwrap());
    }
    for case in c["req_items"].as_array().unwrap() {
        same(&pr::requested_item(&case["pr"]), &case["item"], "requested");
    }
    for case in c["ci_items"].as_array().unwrap() {
        let got = pr::ci_item(&case["repo"]).unwrap_or(Value::Null);
        same(&got, &case["item"], "ci item");
    }
    for (name, want) in c["labels"].as_object().unwrap() {
        assert_eq!(pr::repo_label(name), want.as_str().unwrap(), "label of {name}");
    }
}

#[test]
fn queries_and_clean_text_equal_python() {
    let c = cases();
    assert_eq!(pr::query_prs("me", "2026-11-13"), c["queries"]["prs"].as_str().unwrap());
    assert_eq!(pr::view_query("o/r-1", 12).unwrap(), c["queries"]["view"].as_str().unwrap());
    for x in c["clean"].as_array().unwrap() {
        assert_eq!(pr::clean(x[0].as_str().unwrap(), x[1].as_u64().unwrap() as usize), x[2].as_str().unwrap(), "{}", x[0]);
    }
}

#[test]
fn the_picture_of_a_pull_request_equals_python() {
    let c = cases();
    let now = c["now"].as_f64().unwrap();
    let files = c["view_files"]["rest"].as_array().unwrap();
    same(&Value::Array(pr::view_files(files)), &c["view_files"]["files"], "files");
    for k in ["view", "view_noci", "view_many"] {
        let case = &c[k];
        let old = if k == "view" { &case["old"] } else { &Value::Null };
        let rest: &[Value] = if k == "view" { files } else { &[] };
        let got = pr::view_build(&case["data"], "me", rest, now, old).unwrap();
        same(&got, &case["view"], k);
    }
    assert!(pr::view_build(&json!({"repository": {"pullRequest": null}}), "me", &[], now, &Value::Null).is_err());
}

// ------------------------------------------------------------------------------------------------ the GitHub poll

fn poll_gh(c: &Value) -> Arc<FakeGh> {
    let (open, recent, requested, repos) = (c["poll"]["open"].clone(), c["poll"]["recent"].clone(), c["poll"]["requested"].clone(), c["poll"]["repos"].clone());
    let mut gh = FakeGh::none();
    gh.graphql = Box::new(move |q| {
        if q.contains("search(") {
            Ok(json!({"open": open, "recent": recent, "requested": requested}))
        } else if q.contains("repositories") {
            Ok(repos.clone())
        } else if q.contains("viewer { login }") {
            Ok(json!({"viewer": {"login": "me"}}))
        } else {
            Err(format!("unexpected query {q}"))
        }
    });
    Arc::new(gh)
}

#[test]
fn the_poll_builds_the_state_python_builds_and_the_seen_tap_moves_the_pr() {
    let c = cases();
    let now = c["now"].as_f64().unwrap();
    let dir = scratch("poll");
    let g = GitHub::new(&dir, poll_gh(&c), None);
    assert!(g.poll(now));
    let (ver, st) = g.snapshot();
    same(&st.clone().unwrap(), &c["poll"]["state"], "state after the poll");
    assert_eq!(ver.unwrap().len(), 12);
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(dir.join("github.json")).unwrap()).unwrap(), c["poll"]["state"], "github.json");
    // a new instance reads the saved state back
    assert_eq!(GitHub::new(&dir, Arc::new(FakeGh::none()), None).snapshot().1.unwrap(), c["poll"]["state"]);
    let s = &c["seen"];
    let t = s["now"].as_f64().unwrap();
    let first = g.mark_seen("o/r", 1, t);
    assert_eq!(json!([first.0, first.1]), s["first"]);
    same(&g.snapshot().1.unwrap(), &s["state_after"], "state after Seen");
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(dir.join("pr_seen.json")).unwrap()).unwrap(), s["seen_file"]);
    let again = g.mark_seen("o/r", 1, t + 1.0);
    assert_eq!(json!([again.0, again.1]), s["again"]);
    let unknown = g.mark_seen("o/zz", 1, t);
    assert_eq!(json!([unknown.0, unknown.1]), s["unknown"]);
}

#[test]
fn a_failed_poll_keeps_the_last_good_state_and_says_why() {
    let c = cases();
    let now = c["now"].as_f64().unwrap();
    let dir = scratch("poll_fail");
    let g = GitHub::new(&dir, poll_gh(&c), None);
    assert!(g.poll(now));
    let good = g.snapshot().1.unwrap();
    let mut bad = FakeGh::none();
    bad.graphql = Box::new(|_| Err("gh timed out".into()));
    let g2 = GitHub::new(&dir, Arc::new(bad), None);
    assert!(!g2.poll(now + 180.0));
    let st = g2.snapshot().1.unwrap();
    assert_eq!(st["error"], "gh timed out");
    assert_eq!(st["checked"], (now + 180.0) as i64);
    assert_eq!(st["needs"], good["needs"]);
    assert_eq!(st["ok_at"], good["ok_at"]);
    // no state at all, and the login read fails: the empty state with the error
    let g3 = GitHub::new(&scratch("poll_fail_empty"), Arc::new(FakeGh::none()), None);
    assert!(!g3.poll(now));
    let st = g3.snapshot().1.unwrap();
    assert!(st["error"].as_str().unwrap().contains("unexpected GraphQL call"), "{st}");
    assert_eq!(st["needs"], json!([]));
}

#[test]
fn pictures_are_fetched_per_stamp_with_a_back_off_and_equal_python() {
    let c = cases();
    let now = c["now"].as_f64().unwrap();
    let dir = scratch("views");
    let g = GitHub::new(&dir, poll_gh(&c), None);
    assert!(g.poll(now));
    g.mark_seen("o/r", 1, c["seen"]["now"].as_f64().unwrap());
    let vl = &c["view_lookup"];
    for (k, want) in vl["loading"].as_object().unwrap() {
        let (repo, n) = k.split_once('#').unwrap();
        let got = g.view(repo, n.parse().unwrap());
        assert_eq!(got.clone().unwrap_or(Value::Null), want[1], "loading {k}");
        assert_eq!(want[0] == 200, got.is_some(), "code of {k}");
    }
    let data = c["view"]["data"].clone();
    let files = c["view_files"]["rest"].clone();
    let calls = Arc::new(Mutex::new(vec![]));
    let mut gh = FakeGh::none();
    let cl = calls.clone();
    gh.graphql = Box::new(move |q| {
        cl.lock().unwrap().push(q.to_string());
        Ok(data.clone())
    });
    gh.rest = Box::new(move |_| Ok(files.clone()));
    let g = GitHub::new(&dir, Arc::new(gh), None);
    let fetched = [g.refresh_views(now, 3), g.refresh_views(now + 180.0, 3)];
    assert_eq!(json!(fetched), vl["fetched"]);
    assert_eq!(calls.lock().unwrap()[0], vl["query_example"].as_str().unwrap());
    for (k, want) in vl["after"].as_object().unwrap() {
        let (repo, n) = k.split_once('#').unwrap();
        let got = g.view(repo, n.parse().unwrap());
        assert_eq!(got.clone().unwrap_or(Value::Null), want[1], "after {k}");
    }
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(dir.join("pr_views.json")).unwrap()).unwrap(), vl["views_file"]);
    // a failing picture waits 1, 2, 4 ... cycles
    let mut bad = FakeGh::none();
    bad.graphql = Box::new(|_| Err("boom\nsecond line".into()));
    let g = GitHub::new(&dir, Arc::new(bad), None);
    let mut dir2 = scratch("views_fail");
    std::fs::copy(dir.join("github.json"), dir2.join("github.json")).unwrap();
    let mut bad2 = FakeGh::none();
    bad2.graphql = Box::new(|_| Err("boom\nsecond line".into()));
    let g2 = GitHub::new(&dir2, Arc::new(bad2), None);
    drop(g);
    for (k, want) in vl["failing"].as_array().unwrap().iter().enumerate() {
        g2.refresh_views(now + 360.0 + 180.0 * k as f64, 3);
        let got = g2.view("me/own", 2).unwrap();
        assert_eq!(got["error"], want["me/own#2"]["error"], "error at cycle {k}");
        assert_eq!(got["retry_at"], want["me/own#2"]["retry_at"], "retry_at at cycle {k}");
    }
    dir2.push("x");
}

// ------------------------------------------------------------------------------------------------ the upstream watch

struct Courier1(Mutex<Vec<(String, String)>>);

impl Courier for Courier1 {
    fn say(&self, _: &str, _: &str, _: &str, _: &str) -> (Delivery, String) {
        (Delivery::Unsent, "not used".into())
    }
    fn nudge(&self, a: &Value, text: &str, _: &str) -> Result<(), String> {
        self.0.lock().unwrap().push((a["name"].as_str().unwrap().into(), text.into()));
        Ok(())
    }
}

struct Http(HttpFn, Mutex<Vec<String>>);

impl HttpGet for Http {
    fn get(&self, url: &str) -> Result<String, String> {
        self.1.lock().unwrap().push(url.to_string());
        (self.0)(url)
    }
}

fn watcher(dir: &std::path::Path, list: Vec<Value>, gh: FakeGh, http: Arc<Http>, courier: Arc<Courier1>, session: Option<&str>) -> UpstreamWatch {
    UpstreamWatch::new(dir, Box::new(move || Ok((list.clone(), vec![]))), Arc::new(gh), http, courier, session.map(String::from))
}

fn no_http() -> Arc<Http> {
    Arc::new(Http(Box::new(|u| Err(format!("unexpected GET {u}"))), Mutex::default()))
}

#[test]
fn github_news_equals_python() {
    let c = cases();
    let g = &c["gh_watch"];
    let now = g["now"].as_f64().unwrap();
    let items = g["items"].as_object().unwrap().clone();
    let qitems: Vec<(String, String, i64)> = g["query_items"].as_array().unwrap().iter().map(|x| (x[0].as_str().unwrap().into(), x[1].as_str().unwrap().into(), x[2].as_i64().unwrap())).collect();
    assert_eq!(watch::gql(&qitems).unwrap(), g["query"].as_str().unwrap());
    // two polls, as the poll command does: the first primes (no events), the second reports what changed
    let dir = scratch("gh_watch");
    let answers = Arc::new(Mutex::new(g["data"].as_array().unwrap().clone().into_iter().rev().collect::<Vec<_>>()));
    let mut gh = FakeGh::none();
    let a = answers.clone();
    gh.graphql = Box::new(move |_| Ok(a.lock().unwrap().pop().unwrap()));
    let list: Vec<Value> = items.values().cloned().collect();
    let w = watcher(&dir, list, gh, no_http(), Arc::new(Courier1(Mutex::default())), None);
    let (watched, new, errors, _) = w.poll(now, &[]).unwrap();
    assert_eq!((watched, new), (3, 0));
    assert_eq!(json!(errors), g["first"][2]);
    let doc = w.read().unwrap().unwrap();
    assert_eq!(doc["items"], g["first"][0], "snapshots after the first poll");
    let (_, new2, errors2, _) = w.poll(now + 600.0, &[]).unwrap();
    assert_eq!(json!(errors2), g["second"][2]);
    let doc = w.read().unwrap().unwrap();
    assert_eq!(doc["items"], g["second"][0], "snapshots after the second poll");
    assert_eq!(new2, g["second"][1].as_array().unwrap().len());
    assert_eq!(doc["news"], g["second"][1], "news after the second poll");
    assert_eq!(doc["last"], json!({"t": (now + 600.0) as i64, "ok": false, "errors": g["second"][2], "watched": 3}));
}

fn bz_http(c: &Value, which: usize) -> Arc<Http> {
    let (csv, xml) = (c["bugzilla"]["csv"][which].as_str().unwrap().to_string(), c["bugzilla"]["xml"][which].as_str().unwrap().to_string());
    Arc::new(Http(Box::new(move |u| if u.contains("buglist.cgi") { Ok(csv.clone()) } else if u.contains("show_bug.cgi") { Ok(xml.clone()) } else { Err(format!("unexpected {u}")) }), Mutex::default()))
}

#[test]
fn bugzilla_news_equals_python_and_is_read_at_most_hourly() {
    let c = cases();
    let b = &c["bugzilla"];
    let now = b["now"].as_f64().unwrap();
    let list: Vec<Value> = b["items"].as_object().unwrap().values().cloned().collect();
    let dir = scratch("bz");
    let http1 = bz_http(&c, 0);
    let w = watcher(&dir, list.clone(), FakeGh::none(), http1.clone(), Arc::new(Courier1(Mutex::default())), None);
    let (_, new, errors, _) = w.poll(now, &[]).unwrap();
    assert_eq!((new, errors.len()), (0, 0));
    assert_eq!(w.read().unwrap().unwrap()["items"], b["first"][0]);
    assert_eq!(http1.1.lock().unwrap().len(), 2, "one CSV list and one XML read");
    // a poll within the hour reads nothing from Bugzilla
    let (_, _, _, _) = w.poll(now + 600.0, &[]).unwrap();
    assert_eq!(http1.1.lock().unwrap().len(), 2);
    assert_eq!(w.read().unwrap().unwrap()["items"], b["first"][0]);
    // an hour later: the status change and the new comment of someone else
    let w2 = watcher(&dir, list.clone(), FakeGh::none(), bz_http(&c, 1), Arc::new(Courier1(Mutex::default())), None);
    let (_, new, errors, _) = w2.poll(now + 3600.0, &[]).unwrap();
    assert_eq!(json!(errors), b["second"][2]);
    let doc = w2.read().unwrap().unwrap();
    assert_eq!(doc["items"], b["second"][0]);
    assert_eq!(doc["news"], b["second"][1]);
    assert_eq!(new, b["second"][1].as_array().unwrap().len());
    // Bugzilla down: the old snapshots stay and the error is named
    let down = Arc::new(Http(Box::new(|_| Err("HTTP 500".into())), Mutex::default()));
    let w3 = watcher(&dir, list, FakeGh::none(), down.clone(), Arc::new(Courier1(Mutex::default())), None);
    let (_, _, errors, _) = w3.poll(now + 7200.0, &[]).unwrap();
    assert_eq!(json!(errors), b["failed"][2]);
    assert_eq!(w3.read().unwrap().unwrap()["items"], b["failed"][0]);
    assert_eq!(down.1.lock().unwrap().len(), 2, "the first read and its one retry");
    assert_eq!(watch::parse_xml("<a x=\"1\"><b>t &amp; u</b><b/></a>").unwrap().kids.len(), 2);
    assert!(watch::parse_xml("<a><b></a>").is_err());
}

#[test]
fn a_bugzilla_error_names_the_host_in_lower_case_and_keeps_the_reason_not_the_url() {
    // urllib.parse.urlsplit("https://User@BugZilla.Example.ORG:8080/x").hostname is 'bugzilla.example.org'; the reason of a refused
    // connection is '[Errno 111] Connection refused' (both run with python3), where ureq's text starts with the whole request URL
    let list = vec![json!({"kind": "bugzilla", "repo": "b", "number": 5, "url": "https://User@BugZilla.Example.ORG:8080/show_bug.cgi?id=5", "slugs": ["s"]})];
    let down = Arc::new(Http(Box::new(|_| Err("HTTP 500".into())), Mutex::default()));
    let w = watcher(&scratch("bz-host"), list, FakeGh::none(), down, Arc::new(Courier1(Mutex::default())), None);
    let (_, _, errors, _) = w.poll(1_700_000_000.0, &[]).unwrap();
    assert_eq!(errors, ["bugzilla.example.org: HTTP 500"]);
    // a real connection to a port nothing listens on (the port is free: it was bound a moment ago)
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let err = watch::Ureq.get(&format!("http://127.0.0.1:{port}/buglist.cgi?bug_id=11")).unwrap_err();
    // the errno of a refused connection: 111 on Linux, 61 on macOS
    let errno = if cfg!(target_os = "linux") { 111 } else { 61 };
    assert_eq!(err, format!("cannot connect ([Errno {errno}] Connection refused)"));
}

#[test]
fn the_news_block_the_turn_text_and_the_watch_list_equal_python() {
    let c = cases();
    let dir = scratch("block");
    let w = watcher(&dir, vec![], FakeGh::none(), no_http(), Arc::new(Courier1(Mutex::default())), None);
    assert_eq!(w.block().unwrap(), Value::Null, "no state file: null");
    std::fs::write(dir.join("upstream_watch.json"), c["block"]["doc"].to_string()).unwrap();
    same(&w.block().unwrap(), &c["block"]["block"], "block");
    let t = &c["turn_text"];
    let agents = t["agents"].as_array().unwrap();
    for case in t["cases"].as_array().unwrap() {
        let got = watch::turn_text(&w, case[0].as_str().unwrap(), agents, "Upstream manager", t["now"].as_f64().unwrap()).unwrap();
        assert_eq!(got, case[1].as_str().unwrap(), "turn text for {}", case[0]);
    }
    std::fs::write(dir.join("upstream_watch.json"), t["stale"]["doc"].to_string()).unwrap();
    assert_eq!(watch::turn_text(&w, "sess-1", agents, "Upstream manager", t["now"].as_f64().unwrap()).unwrap(), t["stale"]["text"].as_str().unwrap());
    for x in c["ago"].as_array().unwrap() {
        assert_eq!(watch::ago_text(x[0].as_f64().unwrap()), x[1].as_str().unwrap(), "ago {}", x[0]);
    }
    assert_eq!(Value::Array(watch::parse_watchlist(c["watchlist"]["text"].as_str().unwrap()).0), c["watchlist"]["parsed"]);
    // an unreadable state file is an error, not "no news"
    std::fs::write(dir.join("upstream_watch.json"), "{ torn").unwrap();
    assert!(w.block().unwrap_err().contains("not valid JSON"));
    assert!(w.mark_seen("0123456789ab").is_err());
}

#[test]
fn a_damaged_state_file_and_a_damaged_news_item_are_served_with_their_cause() {
    // stage 6 fix 4 (review items 7, 8): the item vanished, and a corrupt file read as "never polled" (null)
    let dir = scratch("news-damaged");
    let w = watcher(&dir, vec![], FakeGh::none(), no_http(), Arc::new(Courier1(Mutex::default())), None);
    assert_eq!(job::web::upstream::handlers::upstream_block(&w), Value::Null, "never polled stays null");
    let good = |id: &str| json!({"id": id, "source": "src", "text": "t", "url": "u", "t": 1.0});
    std::fs::write(dir.join("upstream_watch.json"), json!({"last": {"t": 1.0, "ok": true, "watched": 1}, "items": {}, "news": [good("aaaaaaaaaaaa"), "BROKEN-NEWS-ITEM", good("bbbbbbbbbbbb")]}).to_string()).unwrap();
    let b = w.block().unwrap();
    let news = b["news"].as_array().unwrap();
    assert_eq!(news.len(), 3, "{news:?}");
    let e = news[1]["error"].as_str().unwrap();
    assert!(e.contains("news item 2") && e.contains("BROKEN-NEWS-ITEM") && e.contains("upstream_watch.json"), "{e}");
    std::fs::write(dir.join("upstream_watch.json"), "{ torn").unwrap();
    let up = job::web::upstream::handlers::upstream_block(&w);
    assert!(up["error"].as_str().is_some_and(|e| e.contains("not valid JSON") && e.contains("upstream_watch.json")), "{up}");
}

#[test]
fn a_seen_tap_marks_one_item_read_and_a_poll_without_ledger_records_the_failure() {
    let c = cases();
    let dir = scratch("seen");
    std::fs::write(dir.join("upstream_watch.json"), c["block"]["doc"].to_string()).unwrap();
    let w = watcher(&dir, vec![], FakeGh::none(), no_http(), Arc::new(Courier1(Mutex::default())), None);
    assert!(w.mark_seen("0123456789ab").unwrap());
    assert!(!w.mark_seen("ba9876543210").unwrap());
    let ids: Vec<String> = w.block().unwrap()["news"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap().to_string()).collect();
    assert!(!ids.contains(&"0123456789ab".to_string()) && ids.contains(&"111111111111".to_string()));
    let broken = UpstreamWatch::new(&dir, Box::new(|| Err("cannot read the ledger: no ledger found on this machine".into())), Arc::new(FakeGh::none()), no_http(), Arc::new(Courier1(Mutex::default())), None);
    let (code, ans) = broken.check_now(1_800_000_000.0, &[]);
    assert_eq!(code, 502);
    assert_eq!(ans["why"], "cannot read the ledger: no ledger found on this machine");
    let b = broken.block().unwrap();
    assert_eq!((b["ok"].clone(), b["errors"].clone(), b["watched"].clone()), (json!(false), json!(["cannot read the ledger: no ledger found on this machine"]), json!(4)));
}

#[test]
fn the_wake_up_is_off_by_default_sent_once_when_on_and_kept_when_the_send_fails() {
    let dir = scratch("wake");
    let item = json!({"kind": "github_pr", "repo": "o/r", "number": 5, "url": "u", "slugs": []});
    let node = |state: &str| json!({"viewer": {"login": "me"}, "r0": {"pullRequest": {"state": state, "reviewDecision": null, "comments": {"nodes": []}, "reviews": {"nodes": []}, "reviewThreads": {"nodes": []}, "commits": {"nodes": []}}}});
    let state = Arc::new(Mutex::new("OPEN".to_string()));
    let mk = |courier: Arc<Courier1>, state: Arc<Mutex<String>>| {
        let mut gh = FakeGh::none();
        let n = node("OPEN");
        gh.graphql = Box::new(move |_| {
            let mut d = n.clone();
            d["r0"]["pullRequest"]["state"] = json!(state.lock().unwrap().clone());
            Ok(d)
        });
        watcher(&dir, vec![item.clone()], gh, no_http(), courier, Some("sess-1"))
    };
    let courier = Arc::new(Courier1(Mutex::default()));
    let w = mk(courier.clone(), state.clone());
    let agents = vec![json!({"id": "sess-1", "name": "Upstream manager", "host": "wsl"})];
    w.poll(1_800_000_000.0, &agents).unwrap(); // primes
    *state.lock().unwrap() = "MERGED".into();
    let (_, new, _, woke) = w.poll(1_800_000_900.0, &agents).unwrap();
    assert_eq!((new, woke.as_str()), (1, "wake-up off"));
    assert!(courier.0.lock().unwrap().is_empty());
    assert!(w.read().unwrap().unwrap().get("wake").is_none(), "off: nothing is kept for later");
    // on: one message, to the session of the file
    std::fs::write(dir.join("upstream_wake.json"), "{\"on\": true}").unwrap();
    *state.lock().unwrap() = "OPEN".into();
    let (_, new, _, woke) = w.poll(1_800_001_800.0, &agents).unwrap();
    assert_eq!((new, woke.as_str()), (1, "wake-up sent (1)"));
    assert_eq!(courier.0.lock().unwrap().len(), 1);
    assert!(courier.0.lock().unwrap()[0].1.starts_with("Upstream watcher: 1 news item(s) since "));
    assert_eq!(w.read().unwrap().unwrap()["wake"]["pending"], 0);
    // the session is not in the list: nothing sent, the count is kept for the next poll
    *state.lock().unwrap() = "CLOSED".into();
    let (_, _, _, woke) = w.poll(1_800_002_700.0, &[]).unwrap();
    assert_eq!(woke, "wake-up not sent: the session is not in the dashboard's list");
    assert_eq!(w.read().unwrap().unwrap()["wake"]["pending"], 1);
    *state.lock().unwrap() = "MERGED".into();
    let (_, _, _, woke) = w.poll(1_800_003_600.0, &agents).unwrap();
    assert_eq!(woke, "wake-up sent (2)");
}

#[test]
fn tell_refusals_and_success_are_as_python() {
    let c = cases();
    let dir = scratch("tell");
    let courier = Arc::new(Courier1(Mutex::default()));
    let w = watcher(&dir, vec![], FakeGh::none(), no_http(), courier.clone(), Some("sess-1"));
    let last = Mutex::new(None);
    let agents = vec![json!({"id": "sess-1", "name": "Upstream manager", "host": "wsl"})];
    let (code, ans) = w.tell(&agents, 1_800_000_000.0, &last);
    assert_eq!((code, ans["why"].as_str().unwrap()), (409, "No unseen upstream news."));
    std::fs::write(dir.join("upstream_watch.json"), c["block"]["doc"].to_string()).unwrap();
    let (code, ans) = w.tell(&[], 1_800_000_000.0, &last);
    assert_eq!((code, ans["why"].as_str().unwrap()), (409, "Not sent: the session is not in the dashboard's list."));
    let (code, ans) = w.tell(&[json!({"id": "sess-1", "name": "a|b"})], 1_800_000_000.0, &last);
    assert_eq!((code, ans["why"].as_str().unwrap()), (409, "Not sent: the session's title contains a | sign."));
    let (code, ans) = w.tell(&[json!({"id": "sess-1", "name": "x", "closed": true})], 1_800_000_000.0, &last);
    assert_eq!((code, ans["why"].as_str().unwrap()), (409, "Not sent: the session is not open."));
    let (code, ans) = w.tell(&agents, 1_800_000_000.0, &last);
    assert_eq!((code, ans["ok"].clone(), ans["n"].clone(), ans["to"].clone()), (200, json!(true), json!(14), json!("Upstream manager")));
    let (code, ans) = w.tell(&agents, 1_800_000_010.0, &last);
    assert_eq!((code, ans["why"].as_str().unwrap()), (429, "Sent 10 s ago. Wait 50 s."));
    assert_eq!(w.tell(&agents, 1_800_000_061.0, &last).0, 200);
    let t0 = std::time::Instant::now();
    while courier.0.lock().unwrap().len() < 2 && t0.elapsed().as_secs() < 5 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(courier.0.lock().unwrap().len(), 2);
}

// ------------------------------------------------------------------------------------------------ the experimental build

#[test]
fn the_experimental_build_view_equals_python() {
    let c = cases();
    let dir = scratch("xb");
    let x = &c["exp_build"];
    assert_eq!(exp_build_view(None), x["unset"]);
    for (name, case) in x["cases"].as_object().unwrap() {
        let p = dir.join(format!("{name}.json"));
        std::fs::write(&p, case["doc"].to_string()).unwrap();
        let got = exp_build_view(Some(&p));
        let want = serde_json::from_str::<Value>(&case["view"].to_string().replace("<PATH>", &p.display().to_string())).unwrap();
        same(&got, &want, name);
    }
    let p = dir.join("bad.json");
    std::fs::write(&p, "{not json").unwrap();
    same(&exp_build_view(Some(&p)), &serde_json::from_str::<Value>(&x["bad_json"].to_string().replace("<PATH>", &p.display().to_string())).unwrap(), "bad json");
    let p = dir.join("missing.json");
    same(&exp_build_view(Some(&p)), &serde_json::from_str::<Value>(&x["missing_file"].to_string().replace("<PATH>", &p.display().to_string())).unwrap(), "missing file");
}

#[test]
fn a_bad_watch_list_line_is_an_error_of_its_own_and_the_good_lines_are_still_watched() {
    // stage 5 merge review 2: a number past i64 failed the whole list; lines with a bad repo or an empty number vanished without a word
    let text = "github_pr\tOwner/good\t5\tu\ts\ngithub_pr\tOwner/big\t99999999999999999999\tu\ts\ngithub_issue\tbad repo\t5\tu\ts\ngithub_pr\to/r\t\tu\ts\nmystery\to/r\t5\tu\ts\nshort\tline\n\n";
    let (items, errors) = watch::parse_watchlist(text);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["repo"], "Owner/good");
    assert_eq!(errors.len(), 5, "{errors:?}");
    for (n, why) in [(2, "out of range"), (3, "not a repository name"), (4, "not a whole number"), (5, "unknown kind"), (6, "fewer than 5")] {
        assert!(errors.iter().any(|e| e.starts_with(&format!("watch list line {n}:")) && e.contains(why)), "line {n}: {errors:?}");
    }
    // served: the poll's answer and its stored errors name each line, and the good item is watched
    let dir = scratch("badlines");
    let list = items.clone();
    let errs = errors.clone();
    let w = UpstreamWatch::new(&dir, Box::new(move || Ok((list.clone(), errs.clone()))), Arc::new(FakeGh::none()), no_http(), Arc::new(Courier1(Mutex::default())), None);
    let (watched, _, answered, _) = w.poll(1_800_000_000.0, &[]).unwrap();
    assert_eq!(watched, 1);
    for e in &errors {
        assert!(answered.contains(e), "{e} missing from {answered:?}");
    }
    let b = w.block().unwrap();
    assert_eq!(b["ok"], json!(false));
    assert!(b["errors"].as_array().unwrap().iter().any(|e| e.as_str().unwrap().contains("line 2")));
}
