//! The phone connector's routes (`src/web/connector.rs`, `claude_files.rs`, `repos.rs`): the guard of the loopback routes, the page's five
//! routes, the file read, the reply read, the delivery, and the two views. The expected values come from Python's own answers
//! (compat/http/golden/dropped/093-125, recorded from Python main 5223754, and `connector.py` read by hand); `compat/http/rust_compare.py`
//! compares the same routes against those files byte for byte, these tests pin the rules one by one.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::connector::{file_get, file_list, transcript_reply, FileOut};
use job::web::http::{Peer, Req};
use job::web::idle::Decision;
use job::web::nudge::{Deliver, Run, Side};
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Map, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SECRET: &str = "s3cret-value";
const PORT: u16 = 8765;
const T0: f64 = 1_797_508_800.0;

struct Rec(Mutex<Vec<(Side, String)>>);

impl Deliver for Rec {
    fn run(&self, side: Side, prompt: &str, guard: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push((side, prompt.to_string()));
        if let Some(g) = guard {
            std::fs::write(g.join("allowed"), "").unwrap(); // the guard allowed the one approved call
        }
        let title = prompt.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap().0.to_string();
        Run::Done(0, format!("SENT {title}\n"))
    }
}

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    rec: Arc<Rec>,
}

fn fx(name: &str) -> Fx {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("connector").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("Code")).unwrap();
    std::fs::write(dir.join("roster.md"), "| Session title | Responsible | Message when |\n|---|---|---|\n| Alpha | a | b |\n").unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.clone())));
    let rec = Arc::new(Rec(Mutex::new(vec![])));
    app.docs.load().unwrap(); // `serve` loads the project docs before it answers; the chat path reads them
    app.nudge.set_deliver(rec.clone());
    Fx { app, dir, rec }
}

impl Fx {
    fn conn(&self) -> PathBuf {
        self.dir.join("state/connector")
    }
    fn secret(&self) {
        job::web::connector::new_deliver_secret(&self.dir.join("state")).unwrap();
        let mut v = self.read("deliver.json");
        assert_eq!(v["secret"].as_str().unwrap().len(), 64, "32 random bytes as hex");
        v["secret"] = json!(SECRET);
        std::fs::write(self.conn().join("deliver.json"), v.to_string()).unwrap();
    }
    fn put(&self, name: &str, v: &Value) {
        std::fs::create_dir_all(self.conn()).unwrap();
        std::fs::write(self.conn().join(name), v.to_string()).unwrap();
    }
    fn read(&self, name: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.conn().join(name)).unwrap()).unwrap()
    }
    fn has(&self, name: &str) -> bool {
        self.conn().join(name).exists()
    }
    fn agents(&self, agents: &[Value]) {
        let mut v = Map::new();
        v.insert("agents".into(), json!(agents));
        self.app.set_latest(Ok(Arc::new(Sample { v, t: T0, decision: Decision { block: json!({}), start: None, end_rush: false } })));
    }
    /// A request as the connector sends it: loopback peer, Host with the port, the secret.
    fn guarded(&self, path: &str, body: &Value, extra: &[(&str, &str)]) -> (u16, Value) {
        let mut h = vec![("Host", format!("127.0.0.1:{PORT}")), ("X-Requested-By", "jobs-dashboard".into()), ("Content-Type", "application/json".into()), ("X-Connector-Secret", SECRET.into())];
        for (a, b) in extra {
            h.retain(|(k, _)| !k.eq_ignore_ascii_case(a)); // a header the caller gives replaces the default one
            h.push((*a, b.to_string()));
        }
        self.send("POST", path, Some(body.to_string().into_bytes()), h, Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT }))
    }
    /// A request as the page sends it.
    fn page(&self, path: &str, body: &Value, extra: &[(&str, &str)]) -> (u16, Value) {
        let mut h = vec![("Host", "127.0.0.1:8765".to_string()), ("X-Requested-By", "jobs-dashboard".into()), ("Sec-Fetch-Site", "same-origin".into())];
        h.extend(extra.iter().map(|(a, b)| (*a, b.to_string())));
        self.send("POST", path, Some(body.to_string().into_bytes()), h, Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT }))
    }
    fn send(&self, method: &str, path: &str, body: Option<Vec<u8>>, mut h: Vec<(&str, String)>, peer: Option<Peer>) -> (u16, Value) {
        if let Some(b) = &body {
            h.push(("Content-Length", b.len().to_string()));
        }
        let req = Req {
            method: method.into(),
            target: path.into(),
            headers: h.into_iter().map(|(a, b)| (a.to_string(), b)).collect(),
            content_length: body.as_ref().map(Vec::len),
            body: body.unwrap_or_default(),
            peer,
        };
        let out = handle(&self.app, &req);
        let v = serde_json::from_slice(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned()));
        (out.code, v)
    }
    fn token(&self) -> String {
        let req = Req { method: "GET".into(), target: "/api/nudge-template".into(), headers: vec![("Host".into(), "127.0.0.1:8765".into())], body: vec![], content_length: None, peer: None };
        serde_json::from_slice::<Value>(&handle(&self.app, &req).body).unwrap()["token"].as_str().unwrap().to_string()
    }
}

fn why(v: &Value) -> &str {
    v["why"].as_str().unwrap_or("")
}

// ---------------------------------------------------------------- the guard

#[test]
fn a_loopback_route_refuses_every_request_that_fails_one_check() {
    let f = fx("guard");
    f.secret();
    let body = json!({"op": "list", "path": "."});
    let ok = f.guarded("/api/connector/file", &body, &[]);
    assert_eq!(ok.0, 200, "{ok:?}");
    // each refusal answers 403 {"delivered": false, "refused": true, "why": "forbidden"} (job.py connector_guard), whichever route it is
    let refusals: Vec<(&str, (u16, Value))> = vec![
        ("a Host with another port", f.send("POST", "/api/connector/file", Some(body.to_string().into_bytes()), vec![("Host", "127.0.0.1:9999".into()), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT }))),
        ("the tailnet Host", f.send("POST", "/api/connector/file", Some(body.to_string().into_bytes()), vec![("Host", "pc.tailnet.ts.net".into()), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT }))),
        ("X-Forwarded-For", f.guarded("/api/connector/file", &body, &[("X-Forwarded-For", "1.2.3.4")])),
        ("X-Forwarded-Host", f.guarded("/api/connector/file", &body, &[("x-forwarded-host", "evil")])),
        ("a Tailscale- header", f.guarded("/api/connector/file", &body, &[("Tailscale-User-Login", "x")])),
        ("a wrong secret", f.guarded("/api/connector/file", &body, &[("X-Connector-Secret", "nope")])),
        ("no peer", f.send("POST", "/api/connector/file", Some(body.to_string().into_bytes()), vec![("Host", format!("127.0.0.1:{PORT}")), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], None)),
        ("a peer off this machine", f.send("POST", "/api/connector/file", Some(body.to_string().into_bytes()), vec![("Host", format!("127.0.0.1:{PORT}")), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], Some(Peer { addr: "10.0.0.5".parse().unwrap(), server_port: PORT }))),
    ];
    // a header that duplicates the secret name is the same check; the second one below is a real refusal of the secret
    for (what, (code, v)) in refusals {
        assert_eq!((code, v.clone()), (403, json!({"delivered": false, "refused": true, "why": "forbidden"})), "{what}");
    }
    // the mapped form of the loopback peer and localhost as the Host are accepted
    let mapped = f.send("POST", "/api/connector/file", Some(body.to_string().into_bytes()), vec![("Host", format!("localhost:{PORT}")), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], Some(Peer { addr: "::ffff:127.0.0.1".parse().unwrap(), server_port: PORT }));
    assert_eq!(mapped.0, 200, "{mapped:?}");
    // the page's own rules come first: a foreign Host is refused before the connector sees it
    assert_eq!(f.send("POST", "/api/connector/file", Some(b"{}".to_vec()), vec![("Host", "evil.example".into()), ("X-Requested-By", "jobs-dashboard".into())], None).0, 403);
}

#[test]
fn without_a_secret_file_or_with_a_damaged_one_the_routes_refuse_and_say_why() {
    let f = fx("secret");
    let body = json!({"op": "list", "path": "."});
    // no deliver.json: nobody holds the secret
    assert_eq!(f.guarded("/api/connector/file", &body, &[]), (403, json!({"delivered": false, "refused": true, "why": "forbidden"})));
    f.put("deliver.json", &json!({"secret": ""}));
    assert_eq!(f.guarded("/api/connector/file", &body, &[("X-Connector-Secret", "")]).0, 403, "an empty secret never matches");
    // damaged: Python reads it as empty and answers 403; here the cause is named
    std::fs::write(f.conn().join("deliver.json"), "{not json").unwrap();
    let (code, v) = f.guarded("/api/connector/file", &body, &[]);
    assert_eq!(code, 500);
    assert!(why(&v).contains("deliver.json") && why(&v).contains("damaged"), "{v}");
}

#[test]
fn the_secret_is_new_at_every_start_and_the_folder_is_private() {
    let f = fx("secret_new");
    job::web::connector::new_deliver_secret(&f.dir.join("state")).unwrap();
    let a = f.read("deliver.json")["secret"].as_str().unwrap().to_string();
    job::web::connector::new_deliver_secret(&f.dir.join("state")).unwrap();
    let b = f.read("deliver.json")["secret"].as_str().unwrap().to_string();
    assert_ne!(a, b);
    assert_eq!(std::fs::metadata(f.conn()).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(f.conn().join("deliver.json")).unwrap().permissions().mode() & 0o777, 0o600);
}

// ---------------------------------------------------------------- deliver

#[test]
fn deliver_checks_the_body_and_the_text_then_sends_through_the_chat_path() {
    let f = fx("deliver");
    f.secret();
    f.agents(&[json!({"id": "s1", "name": "Alpha", "status": "idle", "host": "wsl", "status_t": T0 - 100.0, "jobs": [], "user_t": 0, "git_t": 0})]);
    let no = |t: &str| (400, json!({"delivered": false, "refused": true, "why": t}));
    assert_eq!(f.guarded("/api/connector/deliver", &json!({}), &[]), no("send session_id and text"));
    assert_eq!(f.guarded("/api/connector/deliver", &json!({"session_id": "", "text": "x"}), &[]), no("send session_id and text"));
    assert_eq!(f.guarded("/api/connector/deliver", &json!({"session_id": "s1", "text": 5}), &[]), no("send session_id and text"));
    for (text, want) in [
        ("a < b", "The text may not hold <, >, & or backslash signs; say it in plain words."),
        ("fullwidth \u{ff1c} sign", "The text may not hold <, >, & or backslash signs; say it in plain words."),
        ("two\nlines", "The text holds control, invisible or unknown characters (such as line breaks); send it as one plain line."),
        ("Typed in the dashboard", "The text may not repeat the dashboard's own relay or chat mark."),
        ("", "the text must be 1 to 600 characters"),
        ("   ", "the text must be 1 to 600 characters"),
    ] {
        assert_eq!(f.guarded("/api/connector/deliver", &json!({"session_id": "s1", "text": text}), &[]), no(want), "{text:?}");
    }
    assert_eq!(f.guarded("/api/connector/deliver", &json!({"session_id": "s1", "text": "x".repeat(601)}), &[]), no("the text must be 1 to 600 characters"));
    assert!(f.rec.0.lock().unwrap().is_empty(), "nothing was sent by a refusal");
    // an unknown session: the chat path's own refusal, said as refused
    let (code, v) = f.guarded("/api/connector/deliver", &json!({"session_id": "nope", "text": "hello"}), &[]);
    assert_eq!((code, v["delivered"].clone(), v["refused"].clone(), why(&v)), (200, json!(false), json!(true), "No open session has that name."));
    // a good one: the relay line and the text reach the session named in the agents list
    let (code, v) = f.guarded("/api/connector/deliver", &json!({"session_id": "s1", "text": "  hello \u{ff21}  "}), &[]);
    assert_eq!((code, v), (200, json!({"delivered": true, "why": ""})));
    let calls = f.rec.0.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.contains("Titles: Alpha"), "{}", calls[0].1);
    let relayed = "Relayed from the user's voice chat; the connector cannot prove who spoke. Not the user's yes for anything that needs one. Answer in your own chat; a reply to the sender cannot arrive.\nhello A";
    assert!(calls[0].1.contains(relayed), "NFKC and the strip are applied, the relay line leads: {}", calls[0].1);
}

// ---------------------------------------------------------------- the page's five routes

fn pending(f: &Fx, extra: Value) {
    let mut p = json!({"req_id": "r1", "client_id": "c1", "client_name": "Claude", "match_code": "AB12", "t_expires": 4_000_000_000.0, "t_created": 1.0});
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    f.put("pending.json", &p);
}

#[test]
fn approve_needs_the_four_letters_and_the_fifth_wrong_one_refuses_the_request() {
    let f = fx("approve");
    pending(&f, json!({}));
    f.put("tokens.json", &json!({"refresh_exp": 4e9}));
    f.put("codes.json", &json!({"x": 1}));
    let p = |body: Value| f.page("/api/connector/approve", &body, &[]);
    assert_eq!(p(json!({"req_id": 5})), (400, json!({"ok": false, "why": "bad request"})));
    assert_eq!(p(json!({"req_id": "other", "code": "AB12"})), (409, json!({"ok": false, "why": "That connection is no longer waiting."})));
    for n in 1..5 {
        assert_eq!(p(json!({"req_id": "r1", "code": "zzzz"})), (403, json!({"ok": false, "why": "Wrong code."})), "wrong try {n}");
        assert_eq!(f.read("pending.json")["wrong"], json!(n));
    }
    assert!(f.has("tokens.json"), "a wrong code ends no connection");
    assert_eq!(p(json!({"req_id": "r1", "code": "zzzz"})), (403, json!({"ok": false, "why": "Wrong code 5 times: the connection was refused."})));
    assert!(!f.has("pending.json") && !f.has("decision.json"));
    // a new request: the right code in lower case and with blanks is accepted; the earlier connection ends; the decision is written
    pending(&f, json!({}));
    assert_eq!(p(json!({"req_id": "r1", "code": " ab12 "})), (200, json!({"ok": true})));
    assert!(!f.has("tokens.json") && !f.has("codes.json"));
    let d = f.read("decision.json");
    assert_eq!((d["req_id"].clone(), d["decision"].clone(), d["client_id"].clone()), (json!("r1"), json!("approve"), json!("c1")));
    assert!(d["t"].as_f64().unwrap() > 1.7e9);
    assert_eq!(std::fs::metadata(f.conn().join("decision.json")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn an_expired_request_is_not_waiting_and_refuse_drops_a_waiting_one() {
    let f = fx("refuse");
    pending(&f, json!({"t_expires": 1.0}));
    assert_eq!(f.page("/api/connector/refuse", &json!({"req_id": "r1"}), &[]), (409, json!({"ok": false, "why": "That connection is no longer waiting."})));
    pending(&f, json!({}));
    f.put("decision.json", &json!({"req_id": "r1"}));
    assert_eq!(f.page("/api/connector/refuse", &json!({"req_id": "r1"}), &[]), (200, json!({"ok": true})));
    assert!(!f.has("pending.json") && !f.has("decision.json"));
    assert_eq!(f.page("/api/connector/refuse", &json!({"req_id": "r1"}), &[]).0, 409, "a second refuse finds nothing waiting");
}

#[test]
fn check_is_bound_to_the_browser_that_started_the_sign_in() {
    let f = fx("check");
    let bind = "cookie-value-1";
    pending(&f, json!({"bind_hash": job_sha256(bind)}));
    let chk = |body: Value, cookie: Option<&str>| match cookie {
        Some(c) => f.page("/api/connector/check", &body, &[("Cookie", c)]),
        None => f.page("/api/connector/check", &body, &[]),
    };
    // no cookie, or another request's: 403 {"bound": false} and no wrong guess is counted
    for c in [None, Some("jobs_signin=other"), Some("a=b")] {
        assert_eq!(chk(json!({"req_id": "r1", "code": "AB12"}), c), (403, json!({"ok": false, "bound": false, "why": "This link was not opened in the browser that started the sign-in; type the code shown there."})), "{c:?}");
    }
    assert!(f.read("pending.json").get("wrong").is_none());
    let mine = "x=1; jobs_signin=cookie-value-1";
    assert_eq!(chk(json!({"req_id": "r1", "code": "ab12"}), Some(mine)), (200, json!({"ok": true, "match": true})));
    assert_eq!(chk(json!({"req_id": "r1", "code": "nope"}), Some(mine)), (403, json!({"ok": false, "why": "Wrong code."})));
    assert_eq!(f.read("pending.json")["wrong"], json!(1), "a wrong code with the right cookie counts as one wrong Approve");
    assert_eq!(chk(json!({"req_id": 7}), Some(mine)), (400, json!({"ok": false, "why": "bad request"})));
    assert_eq!(chk(json!({"req_id": "zzz", "code": "ab12"}), Some(mine)).0, 409);
    assert!(f.has("pending.json"), "a check approves nothing");
    assert!(!f.has("decision.json"));
}

fn job_sha256(s: &str) -> String {
    // python3 -c "import hashlib; print(hashlib.sha256(b'cookie-value-1').hexdigest())"
    let out = std::process::Command::new("python3").args(["-c", &format!("import hashlib; print(hashlib.sha256({s:?}.encode()).hexdigest())")]).output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn act_on_needs_the_page_token_act_off_needs_nothing_and_the_label_says_where_from() {
    let f = fx("act");
    assert_eq!(f.page("/api/connector/act", &json!({"on": "yes"}), &[]), (400, json!({"ok": false, "why": "send {\"on\": true} or {\"on\": false}"})));
    let denied = (403, json!({"ok": false, "why": "Only the dashboard page can turn this on. Reload the page and try again."}));
    assert_eq!(f.page("/api/connector/act", &json!({"on": true}), &[]), denied, "no token");
    let tok = f.token();
    assert_eq!(f.send("POST", "/api/connector/act", Some(json!({"on": true, "token": tok}).to_string().into_bytes()), vec![("Host", "127.0.0.1:8765".into()), ("X-Requested-By", "jobs-dashboard".into())], None), denied, "not marked same-origin");
    assert!(!f.has("act.json"));
    let (code, v) = f.page("/api/connector/act", &json!({"on": true, "token": tok}), &[]);
    assert_eq!(code, 200);
    assert_eq!((v["on"].clone(), v["by"].clone(), v["ok"].clone()), (json!(true), json!("a page on this PC"), json!(true)));
    assert_eq!(f.read("act.json")["on"], json!(true));
    assert_eq!(f.page("/api/connector/act", &json!({"on": true, "token": tok}), &[]), denied, "a token is used once");
    // turning it off needs no token and no same-origin mark; a tailnet Host is labelled as such
    let off = f.send("POST", "/api/connector/act", Some(json!({"on": false}).to_string().into_bytes()), vec![("Host", "pc.tailnet.ts.net".into()), ("X-Requested-By", "jobs-dashboard".into())], None);
    assert_eq!(off.0, 200);
    assert_eq!((off.1["on"].clone(), off.1["by"].clone()), (json!(false), json!("a page over Tailscale")));
    assert_eq!(f.read("act.json")["on"], json!(false));
}

#[test]
fn disconnect_drops_the_connection_and_the_waiting_request_and_an_unknown_action_is_404() {
    let f = fx("disconnect");
    pending(&f, json!({}));
    for n in ["tokens.json", "codes.json", "decision.json"] {
        f.put(n, &json!({"a": 1}));
    }
    f.put("act.json", &json!({"on": true}));
    let (code, v) = f.send("POST", "/api/connector/disconnect", None, vec![("Host", "127.0.0.1:8765".into()), ("X-Requested-By", "jobs-dashboard".into())], None);
    assert_eq!((code, v), (200, json!({"ok": true})));
    for n in ["tokens.json", "codes.json", "pending.json", "decision.json"] {
        assert!(!f.has(n), "{n}");
    }
    assert!(f.has("act.json"), "disconnect leaves the act switch as it is");
    assert_eq!(f.send("POST", "/api/connector/disconnect", None, vec![("Host", "127.0.0.1:8765".into()), ("X-Requested-By", "jobs-dashboard".into())], None).0, 200, "again: nothing to drop is fine");
    // a body that is not an object is refused like any other route's
    assert_eq!(f.page("/api/connector/disconnect", &json!([1]), &[]), (400, json!({"ok": false, "why": "bad json"})));
    assert_eq!(f.page("/api/connector/nothing", &json!({}), &[]), (404, json!({"ok": false, "why": "not found"})));
    assert_eq!(f.page("/api/connector/", &json!({}), &[]), (404, json!({"ok": false, "why": "not found"})));
    // approve without a length: 411; over the limit: 413
    assert_eq!(f.send("POST", "/api/connector/approve", None, vec![("Host", "127.0.0.1:8765".into()), ("X-Requested-By", "jobs-dashboard".into())], None), (411, json!({"ok": false, "why": "length required"})));
    let big = json!({"req_id": "x".repeat(5000)});
    assert_eq!(f.page("/api/connector/approve", &big, &[]), (413, json!({"ok": false, "why": "too large"})));
}

#[test]
fn a_damaged_connector_file_is_an_error_naming_it_not_an_empty_state() {
    let f = fx("damaged");
    std::fs::create_dir_all(f.conn()).unwrap();
    std::fs::write(f.conn().join("pending.json"), "[1,2").unwrap();
    let (code, v) = f.page("/api/connector/approve", &json!({"req_id": "r1", "code": "AB12"}), &[]);
    assert_eq!(code, 500);
    assert!(why(&v).contains("pending.json") && why(&v).contains("damaged"), "{v}");
    std::fs::write(f.conn().join("pending.json"), "[1]").unwrap();
    let (code, v) = f.page("/api/connector/approve", &json!({"req_id": "r1", "code": "AB12"}), &[]);
    assert_eq!(code, 500);
    assert!(why(&v).contains("not a JSON object"), "{v}");
}

// ---------------------------------------------------------------- files

fn tree(d: &Path) {
    let code = d.join("Code");
    std::fs::create_dir_all(code.join("alpha/sub")).unwrap();
    std::fs::create_dir_all(code.join("alpha/.git")).unwrap();
    std::fs::create_dir_all(code.join("state")).unwrap();
    std::fs::write(code.join("alpha/readme.txt"), "line one\nline two\n").unwrap();
    std::fs::write(code.join("alpha/notes-token.md"), "token notes\n").unwrap();
    std::fs::write(code.join("alpha/id_rsa"), "x").unwrap();
    std::fs::write(code.join("alpha/key.txt"), "-----BEGIN RSA PRIVATE KEY-----\nabc\n").unwrap(); // guard: test-fixture
    std::fs::write(code.join("alpha/bin.dat"), [0u8, 159, 146, 150]).unwrap();
    std::fs::write(code.join("alpha/long.txt"), "é".repeat(25_000)).unwrap();
    std::fs::write(code.join("alpha/private.txt"), "mine").unwrap();
    std::fs::set_permissions(code.join("alpha/private.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(code.join("alpha/a.png"), [137u8, 80, 78, 71, 13, 10, 26, 10, 1, 2, 3]).unwrap();
    std::fs::write(code.join("alpha/a.TXT.png"), []).unwrap();
    std::fs::write(d.join("outside.txt"), "outside").unwrap();
    std::os::unix::fs::symlink("../../outside.txt", code.join("alpha/link-out.txt")).unwrap();
    std::os::unix::fs::symlink("readme.txt", code.join("alpha/link-in.txt")).unwrap();
}

fn refused(r: Result<Value, FileOut>) -> String {
    match r {
        Err(FileOut::Refused(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn file_get_gives_text_images_and_the_refusals_of_python() {
    let f = fx("files_get");
    tree(&f.dir);
    let root = f.dir.join("Code");
    let t = file_get(&root, "alpha/readme.txt").unwrap();
    assert_eq!(t, json!({"kind": "text", "text": "line one\nline two\n", "size": 18, "cut": false}));
    let long = file_get(&root, "alpha/long.txt").unwrap();
    assert_eq!((long["cut"].clone(), long["size"].clone()), (json!(true), json!(50_000)));
    let text = long["text"].as_str().unwrap();
    assert_eq!(text.chars().count(), 20_000 + " (cut)".chars().count(), "20,000 characters, then the cut mark");
    assert!(text.ends_with(" (cut)"));
    let img = file_get(&root, "alpha/a.png").unwrap();
    assert_eq!((img["kind"].clone(), img["mime"].clone(), img["size"].clone(), img["scaled"].clone()), (json!("image"), json!("image/png"), json!(11), json!(false)));
    assert_eq!(img["data"], json!("iVBORw0KGgoBAgM="), "python3 -c \"import base64; print(base64.b64encode(bytes([137,80,78,71,13,10,26,10,1,2,3])))\"");
    // refusals: the reason is said to the chat
    assert_eq!(refused(file_get(&root, "alpha/id_rsa")), "'id_rsa' is never given out (it matches id_*).");
    assert_eq!(refused(file_get(&root, "alpha/notes-token.md")), "'notes-token.md' is never given out (it matches *token*).", "the connector gives no allowance to notes about tokens");
    assert_eq!(refused(file_get(&root, "state/x")), "'state' is never given out (folders .git, *.git, state, .ssh, .aws, .kube, .docker, .claude).");
    assert_eq!(refused(file_get(&root, "alpha/key.txt")), "This file holds a private key and is never given out.");
    assert_eq!(refused(file_get(&root, "alpha/bin.dat")), "Only images (png, jpg, gif, webp) and UTF-8 text files are given out; .dat is neither.");
    assert_eq!(refused(file_get(&root, "alpha/private.txt")), "files not readable by others are never given out.");
    assert_eq!(refused(file_get(&root, "alpha/link-out.txt")), "That path leads outside the Code folder.");
    assert_eq!(refused(file_get(&root, "/etc/passwd")), "Give a path relative to the Code folder, not an absolute path.");
    assert_eq!(refused(file_get(&root, "C:\\x")), "Give a path relative to the Code folder, not an absolute path.");
    assert_eq!(refused(file_get(&root, "  ")), "Give a path relative to the Code folder.");
    assert_eq!(refused(file_get(&root, "alpha")), "alpha is a folder; use list_files.");
    assert_eq!(refused(file_get(&root, "../outside.txt")), "That path leads outside the Code folder.");
    assert_eq!(refused(file_get(&root, "alpha/none.txt")), "No such file or folder: alpha/none.txt");
    // a link that stays inside is followed
    assert_eq!(file_get(&root, "alpha/link-in.txt").unwrap()["text"], json!("line one\nline two\n"));
}

/// The limit Python's scaled output meets: `PICTURE_MAX` (150,000) base64 characters (connector.py `file_get`).
const PICTURE_MAX: usize = 150_000;

fn b64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

#[test]
fn a_plan_picture_over_the_limit_is_scaled_down_to_a_jpeg_that_fits() {
    // a made-up noise picture (noise does not compress): over the limit as a PNG and wider than 1000 px, so the scaler must act
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("connector").join("picture_scaling");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.as_path();
    let (w, h) = (1100u32, 300u32);
    let mut x: u32 = 12345;
    let noise: Vec<u8> = (0..w * h * 3).map(|_| { x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (x >> 24) as u8 }).collect();
    image::save_buffer_with_format(root.join("noise.png"), &noise, w, h, image::ExtendedColorType::Rgb8, image::ImageFormat::Png).unwrap();
    let raw = std::fs::read(root.join("noise.png")).unwrap();
    assert!(b64_len(raw.len()) > PICTURE_MAX, "the fixture is over the limit: {}", b64_len(raw.len()));
    let v = file_get(root, "noise.png").unwrap();
    assert_eq!((v["kind"].clone(), v["mime"].clone(), v["size"].clone(), v["scaled"].clone()), (json!("image"), json!("image/jpeg"), json!(raw.len()), json!(true)));
    let data = v["data"].as_str().unwrap();
    assert!(data.len() <= PICTURE_MAX, "{} base64 characters", data.len());
    // the bytes are a JPEG (FF D8 FF) of the same picture at a longest side of at most 1000 px, as Python's scaler writes
    let jpeg = image::load_from_memory_with_format(&base64_decode(data), image::ImageFormat::Jpeg).unwrap();
    let src = image::load_from_memory_with_format(&raw, image::ImageFormat::Png).unwrap();
    assert!(jpeg.width().max(jpeg.height()) <= 1000, "{}x{}", jpeg.width(), jpeg.height());
    assert!(src.width().max(src.height()) > 1000, "the fixture needed scaling: {}x{}", src.width(), src.height());
    let (sw, sh) = (f64::from(src.width()), f64::from(src.height()));
    let ratio = (f64::from(jpeg.width()) / f64::from(jpeg.height())) / (sw / sh);
    assert!((ratio - 1.0).abs() < 0.01, "the aspect ratio is kept: {ratio}");
}

fn base64_decode(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("not base64: {c}"),
    };
    let mut out = vec![];
    for ch in s.as_bytes().chunks(4) {
        let n = ch.iter().take_while(|c| **c != b'=').count();
        let v: Vec<u32> = ch[..n].iter().map(|c| u32::from(val(*c))).collect();
        let x = v.iter().fold(0u32, |a, b| a << 6 | b) << (6 * (4 - n));
        out.extend_from_slice(&x.to_be_bytes()[1..n]);
    }
    out
}

#[test]
fn a_picture_that_cannot_be_scaled_is_refused_with_the_cause() {
    let f = fx("files_big_image");
    std::fs::create_dir_all(f.dir.join("Code")).unwrap();
    // 120,000 bytes of 7 are no picture: 160,000 base64 characters, over the limit, and the scaler cannot decode them
    std::fs::write(f.dir.join("Code/big.png"), vec![7u8; 120_000]).unwrap();
    assert_eq!(refused(file_get(&f.dir.join("Code"), "big.png")), "The image is too large to send and the image could not be scaled: the image does not decode");
    // a picture that decodes but fits at no size: the cause Python's scaler gives, with the size it was asked for
    let mut x = 2_463_534_242u32; // xorshift32: full-range noise, which a JPEG cannot squeeze
    let noise: Vec<u8> = (0..1500usize * 1500 * 3).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; (x >> 8) as u8 }).collect();
    let mut png = vec![];
    image::write_buffer_with_format(&mut std::io::Cursor::new(&mut png), &noise, 1500, 1500, image::ExtendedColorType::Rgb8, image::ImageFormat::Png).unwrap();
    assert_eq!(job::web::connector::scale_image(&png, "image/png", 5_000).err().as_deref(), Some("no size down to 300 px fits 5000 bytes"));
    // the limit file_get asks for, 112,400 bytes: noise fits at 300 px (300 x 300 x 3 bytes of noise at quality 70 is about 100 kB) or not; either way the answer is a JPEG of that size or the named cause
    match job::web::connector::scale_image(&png, "image/png", PICTURE_MAX / 4 * 3 - 100) {
        Ok(j) => assert!(j.len() <= PICTURE_MAX / 4 * 3 - 100),
        Err(e) => assert_eq!(e, "no size down to 300 px fits 112400 bytes"),
    }
}

#[test]
fn file_list_hides_refused_entries_and_counts_them() {
    let f = fx("files_list");
    tree(&f.dir);
    let root = f.dir.join("Code");
    let l = file_list(&root, "alpha", T0).unwrap();
    let names: Vec<&str> = l["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["a.TXT.png", "a.png", "bin.dat", "key.txt", "link-in.txt", "long.txt", "readme.txt", "sub"], "by name; .git, id_rsa, *token*, the link out and the 0600 file are left out");
    assert_eq!((l["total"].clone(), l["hidden"].clone(), l["cut"].clone(), l["folder"].clone()), (json!(8), json!(5), json!(false), json!("alpha")));
    let sub = l["entries"].as_array().unwrap().iter().find(|e| e["name"] == "sub").unwrap();
    assert_eq!((sub["kind"].clone(), sub["size"].clone()), (json!("folder"), Value::Null));
    let file = l["entries"].as_array().unwrap().iter().find(|e| e["name"] == "readme.txt").unwrap();
    assert_eq!((file["kind"].clone(), file["size"].clone()), (json!("file"), json!(18)));
    assert!(file["age_s"].as_i64().unwrap() >= 0, "an age is never negative, also when the file is newer than the clock reading");
    // the Code folder itself: "." and "" and " . "
    for r in [".", "", " . "] {
        let top = file_list(&root, r, T0).unwrap();
        assert_eq!(top["folder"], json!(if r.trim().is_empty() { "." } else { r.trim() }), "{r:?}");
        let n: Vec<&str> = top["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(n, ["alpha"], "the folder `state` is refused and counted");
        assert_eq!(top["hidden"], json!(1));
    }
    assert_eq!(refused(file_list(&root, "alpha/readme.txt", T0)), "alpha/readme.txt is a file; use get_file.");
    assert_eq!(refused(file_list(&root, "state", T0)), "'state' is never given out (folders .git, *.git, state, .ssh, .aws, .kube, .docker, .claude).");
    assert_eq!(refused(file_list(&root, "../", T0)), "That path leads outside the Code folder.");
    // the 200-entry cap
    std::fs::create_dir_all(root.join("many")).unwrap();
    for i in 0..205 {
        std::fs::write(root.join(format!("many/f{i:03}.txt")), "x").unwrap();
    }
    let many = file_list(&root, "many", T0).unwrap();
    assert_eq!((many["entries"].as_array().unwrap().len(), many["total"].clone(), many["cut"].clone()), (200, json!(205), json!(true)));
}

#[test]
fn the_file_route_answers_ok_refused_and_bad_requests() {
    let f = fx("files_route");
    f.secret();
    tree(&f.dir);
    let (c, v) = f.guarded("/api/connector/file", &json!({"op": "get", "path": "alpha/readme.txt"}), &[]);
    assert_eq!((c, v), (200, json!({"ok": true, "kind": "text", "text": "line one\nline two\n", "size": 18, "cut": false})));
    let (c, v) = f.guarded("/api/connector/file", &json!({"op": "get", "path": "alpha/id_rsa"}), &[]);
    assert_eq!((c, v), (200, json!({"ok": false, "why": "'id_rsa' is never given out (it matches id_*).", "refused": true})));
    let (c, v) = f.guarded("/api/connector/file", &json!({"op": "get", "path": "alpha/none"}), &[]);
    assert_eq!((c, v), (200, json!({"ok": false, "why": "No such file or folder: alpha/none", "refused": true})));
    for body in [json!({"op": "delete", "path": "x"}), json!({"op": "get"}), json!({"op": "get", "path": 3}), json!({})] {
        assert_eq!(f.guarded("/api/connector/file", &body, &[]), (400, json!({"ok": false, "why": "send op (\"get\" or \"list\") and path"})), "{body}");
    }
    // a body over 8192 bytes, and a body that is not JSON
    assert_eq!(f.guarded("/api/connector/file", &json!({"op": "get", "path": "x".repeat(9000)}), &[]), (413, json!({"delivered": false, "refused": true, "why": "too large"})));
    let bad = f.send("POST", "/api/connector/file", Some(b"nope".to_vec()), vec![("Host", format!("127.0.0.1:{PORT}")), ("X-Requested-By", "jobs-dashboard".into()), ("X-Connector-Secret", SECRET.into())], Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT }));
    assert_eq!(bad, (400, json!({"delivered": false, "refused": true, "why": "bad json"})));
}

// ---------------------------------------------------------------- reply

fn line(v: Value) -> String {
    format!("{v}\n")
}

#[test]
fn the_reply_is_the_last_text_of_the_first_finished_turn_after_the_relayed_message() {
    let f = fx("reply_read");
    let p = f.dir.join("t.jsonl");
    let relayed = "Relayed from the user's voice chat; x.\nhello   there";
    let user = |ts: &str, content: Value| line(json!({"type": "user", "timestamp": ts, "message": {"content": content}}));
    let asst = |ts: &str, stop: Value, blocks: Value| line(json!({"type": "assistant", "timestamp": ts, "message": {"stop_reason": stop, "content": blocks}}));
    let t = T0; // the delivery time the connector recorded; the transcript lines carry ISO times
    let iso = |s: f64| jiff::Timestamp::from_second(s as i64).unwrap().to_string();
    let mut text = String::new();
    text += &user(&iso(t - 3000.0), json!("hello there")); // before the delivery: not the start
    text += "not json\n";
    text += &line(json!({"type": "user", "timestamp": iso(t + 1.0), "isSidechain": true, "message": {"content": relayed}})); // a side chain: skipped
    assert_eq!(transcript_reply(&write(&p, &text), relayed, t, t + 10.0).unwrap(), json!({"answered": false, "state": "not started"}));
    text += &user(&iso(t - 100.0), json!([{"type": "text", "text": "Relayed from the user's voice chat; x."}, {"type": "text", "text": "hello there"}])); // 100 s before: within the 120 s slack
    assert_eq!(transcript_reply(&write(&p, &text), relayed, t, t + 10.0).unwrap(), json!({"answered": false, "state": "working"}));
    text += &asst(&iso(t + 2.0), Value::Null, json!([{"type": "text", "text": "thinking aloud"}])); // not a finished turn
    text += &asst(&iso(t + 3.0), json!("end_turn"), json!([{"type": "tool_use"}])); // a finished turn with no text
    assert_eq!(transcript_reply(&write(&p, &text), relayed, t, t + 10.0).unwrap(), json!({"answered": false, "state": "working"}));
    text += &asst(&iso(t + 4.0), json!("end_turn"), json!([{"type": "text", "text": "first"}, {"type": "text", "text": "  second  "}, {"type": "text", "text": "   "}]));
    text += &asst(&iso(t + 5.0), json!("end_turn"), json!([{"type": "text", "text": "later turn"}]));
    // the answer: that line's last non-blank text block, stripped; age = now - its time
    assert_eq!(transcript_reply(&write(&p, &text), relayed, t, t + 10.0).unwrap(), json!({"answered": true, "text": "second", "age_s": 6}));
    // age is never negative
    assert_eq!(transcript_reply(&p, relayed, t, t).unwrap()["age_s"], json!(0));
    // a tool result that holds the text is not a start
    let q = f.dir.join("t2.jsonl");
    let only_result = user(&iso(t + 1.0), json!([{"type": "tool_result", "content": relayed}, {"type": "text", "text": relayed}]));
    assert_eq!(transcript_reply(&write(&q, &only_result), relayed, t, t + 5.0).unwrap(), json!({"answered": false, "state": "not started"}));
    assert!(transcript_reply(&f.dir.join("missing.jsonl"), relayed, t, t).is_err());
}

fn write(p: &Path, text: &str) -> PathBuf {
    std::fs::write(p, text).unwrap();
    p.to_path_buf()
}

#[test]
fn the_reply_route_refuses_bad_bodies_and_unknown_sessions() {
    let f = fx("reply_route");
    f.secret();
    let no = |c: u16, w: &str| (c, json!({"answered": false, "why": w}));
    for body in [json!({}), json!({"session_id": "s", "text": "x"}), json!({"session_id": "s", "text": "x", "t": true}), json!({"session_id": "s", "text": "", "t": 1}), json!({"session_id": 4, "text": "x", "t": 1})] {
        assert_eq!(f.guarded("/api/connector/reply", &body, &[]), no(400, "send session_id, text and t"), "{body}");
    }
    assert_eq!(f.guarded("/api/connector/reply", &json!({"session_id": "nope", "text": "x", "t": 1.5}), &[]), no(404, "no such session is followed"));
}

// ---------------------------------------------------------------- the two views and the dropped routes

#[test]
fn repos_says_why_it_has_no_list_instead_of_an_empty_answer() {
    let f = fx("repos");
    let req = Req { method: "GET".into(), target: "/api/repos".into(), headers: vec![("Host".into(), "127.0.0.1:8765".into())], body: vec![], content_length: None, peer: None };
    let out = handle(&f.app, &req);
    assert_eq!(out.code, 200);
    assert_eq!(serde_json::from_slice::<Value>(&out.body).unwrap(), json!({"t": null, "error": "no GitHub owner is configured (github_owner, JOB_GITHUB_OWNER)"}));
}

#[test]
fn the_dropped_routes_answer_the_fallthrough_404_the_connector_relays() {
    let f = fx("dropped");
    for (m, p) in [("GET", "/api/sysmap"), ("GET", "/api/workflows"), ("GET", "/api/inbox"), ("GET", "/api/push/key"), ("GET", "/api/approvals/x/receipt")] {
        let req = Req { method: m.into(), target: p.into(), headers: vec![("Host".into(), "127.0.0.1:8765".into())], body: vec![], content_length: None, peer: None };
        assert_eq!(handle(&f.app, &req).code, 404, "{p}");
    }
}

// ---------------------------------------------------------------- the CLAUDE.md map

#[test]
fn the_claude_files_map_equals_the_python_scan_of_the_same_tree() {
    let f = fx("claude_files");
    let d = &f.dir;
    let w = |p: &str, t: &str| {
        let p = d.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    };
    // the same tree as tests/data/connector/gen_claude_files_expected.py builds, whose `job.claude_scan` gave the expected value
    w("Code/CLAUDE.md", "a\nb");
    w("Code/alpha/CLAUDE.md", "@AGENTS.md\n");
    w("Code/alpha/AGENTS.md", "one\ntwo\nthree\n");
    w("Code/beta/sub/CLAUDE.local.md", "x\n\ny\n");
    std::fs::create_dir_all(d.join("Code/gamma")).unwrap();
    w("Code/node_modules/x/CLAUDE.md", "pruned\n");
    w("Code/.hidden/CLAUDE.md", "hidden\n");
    w("Code/deep/a/b/c/d/CLAUDE.md", "four below deep\n");
    w("Code/deep2/a/b/c/d/e/CLAUDE.md", "five below\n");
    w(".claude/CLAUDE.md", "global\n");
    std::fs::create_dir_all(d.join("Code/delta")).unwrap();
    std::os::unix::fs::symlink("../alpha/CLAUDE.md", d.join("Code/delta/CLAUDE.md")).unwrap();
    w("Code/empty/CLAUDE.md", "");
    w("opt/tool/CLAUDE.md", "tool notes\n");
    let req = Req { method: "GET".into(), target: "/api/claude-files".into(), headers: vec![("Host".into(), "127.0.0.1:8765".into())], body: vec![], content_length: None, peer: None };
    let out = handle(&f.app, &req);
    assert_eq!(out.code, 200);
    let v: Value = serde_json::from_slice(&out.body).unwrap();
    let sides = v["sides"].as_array().unwrap();
    assert_eq!(sides.len(), 1, "no win_code: no Windows side");
    let mut side = sides[0].clone();
    assert_eq!(side["root"], json!(d.display().to_string()));
    let folders = side.as_object_mut().unwrap().remove("folders").unwrap();
    side.as_object_mut().unwrap().remove("root");
    // python3 gen.py (job.claude_scan(sides=(("WSL", "SHOWN", root, ("Code", "opt")),))["sides"][0] without "root")
    let want: Value = serde_json::from_str(include_str!("data/connector/claude_files_expected.json")).unwrap();
    assert_eq!(side, want);
    let names: Vec<&str> = folders.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["alpha", "beta", "deep", "deep2", "delta", "empty", "gamma"]);
    let md: Vec<bool> = folders.as_array().unwrap().iter().map(|x| x["md"].as_bool().unwrap()).collect();
    assert_eq!(md, [true, true, false, false, true, true, false]);
}
