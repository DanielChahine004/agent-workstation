//! The push-alerts add-on (spec plan/specs/apps_core.md, item 5): `job _push init|serve`, the command of the app in `apps/push/`.
//!
//! Flow: `serve` polls the core's `GET /api/status` -> `notify::Notifier::step` finds the events Python pushes on -> each message
//! is encrypted for each subscribed browser (RFC 8291) and POSTed to its push service with a VAPID token (RFC 8292). The dashboard
//! page (the app's inject script) subscribes through this process's small HTTP API, which the core proxies at
//! `/apps/push/api/*`. State is the app's folder in the core's state folder (`$JOB_APP_STATE`, per app); Python's `state/webpush/` is only read, by `init`.

pub mod crypto;
pub mod notify;
pub mod store;

use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use store::Store;

const BODY_MAX: usize = 16384;
const POLL_S: u64 = 5;

const USAGE: &str = "usage: job _push init --state DIR --sub https://DASHBOARD [--from PYTHON_WEBPUSH_DIR]\n       job _push serve        (env: PORT, JOB_APP_SECRET, JOB_APP_STATE, JOB_CORE_URL; set by the core for the add-on's command)\n";

fn env(k: &str) -> Result<String, String> {
    std::env::var(k).ok().filter(|v| !v.is_empty()).ok_or_else(|| format!("the environment variable {k} is not set (the core sets it for an add-on's command)"))   // fallback: the error below names the missing variable
}

/// Entry point of `job _push ...`; the exit code.
pub fn main(args: &[String]) -> i32 {
    let r = match args.first().map(String::as_str) {
        Some("init") => init_cmd(&args[1..]),
        Some("serve") => serve(),
        _ => Err(USAGE.trim_end().to_string()),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("job _push: {e}");
            2
        }
    }
}

fn init_cmd(args: &[String]) -> Result<(), String> {
    let (mut state, mut from, mut sub) = (None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut v = |n: &str| it.next().cloned().ok_or_else(|| format!("{n} needs a value"));
        match a.as_str() {
            "--state" => state = Some(PathBuf::from(v("--state")?)),
            "--from" => from = Some(PathBuf::from(v("--from")?)),
            "--sub" => sub = Some(v("--sub")?),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    let (Some(state), Some(sub)) = (state, sub) else { return Err(format!("--state and --sub are required\n{USAGE}")) };
    println!("{}", store::init(&state, from.as_deref(), &sub)?);
    Ok(())
}

fn response(code: u16, ct: &str, body: &str) -> Vec<u8> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        _ => "Error",
    };
    format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}

/// What the add-on needs to answer and send.
pub struct Ctx {
    pub store: Arc<Store>,
    pub vapid: crypto::Vapid,
    pub contact: String,
    pub allow_local: bool,
    /// `$JOB_APP_SECRET`: every call must carry it (`X-Job-App-Secret`), so only the core's proxy can reach the add-on.
    pub secret: String,
}

/// Encrypt and POST one message; the push service's HTTP status (None when unreachable). 404 and 410 delete the subscription.
pub fn send_one(c: &Ctx, sub: &Value, payload: &Value, urgency: &str) -> Option<u16> {
    let ep = sub["endpoint"].as_str().unwrap_or("");   // fallback: the store checked every endpoint is text when it was opened; this is only the log label
    let who = format!("{}/…{}", ep.split('/').nth(2).unwrap_or(""), &ep[ep.len().saturating_sub(6)..]);   // fallback: the label of a log line only
    let r = (|| -> Result<u16, String> {
        let key = |k: &str| sub["keys"][k].as_str().ok_or_else(|| format!("the subscription has no `{k}` key"));
        let (p, a) = (crypto::unb64u(key("p256dh")?)?, crypto::unb64u(key("auth")?)?);
        let body = crypto::encrypt(payload.to_string().as_bytes(), &p, &a)?;
        let aud = ep.split('/').take(3).collect::<Vec<_>>().join("/");
        let jwt = c.vapid.jwt(&aud, crate::core::when::now(), &c.contact)?;
        let res = ureq::post(ep)
            .timeout(Duration::from_secs(10))
            .set("Authorization", &format!("vapid t={jwt}, k={}", c.vapid.public))
            .set("Content-Encoding", "aes128gcm")
            .set("Content-Type", "application/octet-stream")
            .set("TTL", "86400")
            .set("Urgency", urgency)
            .send_bytes(&body);
        match res {
            Ok(r) => Ok(r.status()),
            Err(ureq::Error::Status(code, r)) => {
                if code == 404 || code == 410 {
                    c.store.remove(ep)?;
                    eprintln!("push: {who}: gone ({code}), subscription deleted");
                } else {
                    eprintln!("push: {who}: HTTP {code} {}", r.into_string().unwrap_or_default().chars().take(200).collect::<String>());   // fallback: the body of an error answer is only logged, and an unreadable one logs as empty
                }
                Ok(code)
            }
            Err(e) => Err(format!("{e}")),
        }
    })();
    match r {
        Ok(code) => Some(code),
        Err(e) => {
            eprintln!("push: {who}: send failed: {e}");
            None
        }
    }
}

fn kinds_of(p: &Map<String, Value>) -> Result<Option<Vec<String>>, String> {
    match p.get("kinds") {
        None | Some(Value::Null) => Ok(None),
        Some(k) => store::check_kinds(k).map(Some),
    }
}

/// `POST /api/<action>` (Python `push_post`): the answer's code and JSON or text body.
pub fn api_post(c: &Ctx, action: &str, body: &[u8], now: f64) -> (u16, String) {
    let bad = |m: &str| (400, m.to_string());
    let p: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return bad("bad json"),   // fallback: the caller gets a 400 answer, bad json
    };
    let Some(p) = p.as_object() else { return bad("bad json") };
    if !["subscribe", "unsubscribe", "prefs", "snooze", "test", "status"].contains(&action) {
        return (404, "not found".into());
    }
    let kinds = match kinds_of(p) {
        Ok(k) => k,
        Err(e) => return bad(&e),
    };
    let ok = |v: Value| {
        let mut m = Map::new();
        m.insert("ok".into(), json!(true));
        if let Value::Object(o) = v {
            m.extend(o);
        }
        (200, Value::Object(m).to_string())
    };
    let err = |e: String| (500, e);
    if action == "subscribe" {
        let (ep, p256dh, auth) = match store::check_subscription(p.get("subscription").unwrap_or(&Value::Null), c.allow_local) {   // fallback: a missing subscription is Null, which check_subscription answers with bad subscription (400)
            Ok(r) => r,
            Err(e) => return bad(&e),
        };
        let label: String = p.get("label").map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_string)).unwrap_or_default().chars().take(60).collect::<String>().trim().to_string();   // fallback: an absent label is empty, as Python str(label or "")
        let s = match c.store.upsert(&ep, &p256dh, &auth, &label, kinds, p.get("old_endpoint").and_then(Value::as_str)) {
            Ok(s) => s,
            Err(e) => return err(e),
        };
        return ok(json!({"kinds": s["kinds"], "snooze_until": s["snooze_until"], "label": s["label"]}));
    }
    let Some(ep) = p.get("endpoint").and_then(Value::as_str).filter(|e| e.len() <= 1024 && (e.starts_with("https://") || (c.allow_local && e.starts_with("http://127.0.0.1")))) else { return bad("bad endpoint") };
    if action == "unsubscribe" {
        return match c.store.remove(ep) {
            Ok(r) => ok(json!({"removed": r})),
            Err(e) => err(e),
        };
    }
    let Some(s) = c.store.get(ep) else { return (404, "unknown subscription".into()) };
    match action {
        "status" => ok(json!({"kinds": s["kinds"], "snooze_until": s["snooze_until"], "label": s["label"]})),
        "prefs" => {
            let Some(k) = kinds else { return bad("bad kinds") };
            match c.store.update(ep, json!({"kinds": k}).as_object().expect("object")) {
                Ok(_) => ok(json!({"kinds": k})),
                Err(e) => err(e),
            }
        }
        "snooze" => {
            let Some(mins) = p.get("minutes").filter(|m| !m.is_boolean()).and_then(Value::as_f64).filter(|m| (0.0..=7.0 * 1440.0).contains(m)) else { return bad("bad minutes") };
            let until = if mins > 0.0 { (now + mins * 60.0) as i64 } else { 0 };
            match c.store.update(ep, json!({"snooze_until": until}).as_object().expect("object")) {
                Ok(_) => ok(json!({"snooze_until": until})),
                Err(e) => err(e),
            }
        }
        _ => {
            let payload = notify::make_payload("Workstation test", "Push notifications are working.", "test", "test", "/", None, None);
            let code = send_one(c, &s, &payload, "normal"); // synchronous: the answer says what the push service replied
            let good = code.is_some_and(|c| (200..300).contains(&c));
            (if good { 200 } else { 502 }, json!({"ok": good, "status": code}).to_string())
        }
    }
}

/// `(method, path, headers, body)` of one request.
type Request = (String, String, Vec<(String, String)>, Vec<u8>);

fn read_request(s: &mut TcpStream) -> Result<Request, (u16, String)> {
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| (400, e.to_string()))?;
    let mut buf = vec![];
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16384 {
            return Err((413, "too large".into()));
        }
        let n = s.read(&mut chunk).map_err(|e| (400, e.to_string()))?;
        if n == 0 {
            return Err((400, "closed".into()));
        }
        buf.extend(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.lines();
    let mut rl = lines.next().unwrap_or("").split(' ');   // fallback: a malformed request line gives an empty method and path, which no route matches (404)
    let (method, path) = (rl.next().unwrap_or("").to_string(), rl.next().unwrap_or("").to_string());   // fallback: as the line above: no route matches an empty method or path
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok());   // fallback: a Content-Length that is absent or not a number is answered 411 for a POST
    let mut body = buf[end + 4..].to_vec();
    if method == "POST" {
        let Some(n) = len else { return Err((411, "length required".into())) };
        if n > BODY_MAX {
            return Err((413, "too large".into()));
        }
        while body.len() < n {
            let k = s.read(&mut chunk).map_err(|e| (400, e.to_string()))?;
            if k == 0 {
                return Err((400, "closed".into()));
            }
            body.extend(&chunk[..k]);
        }
        body.truncate(n);
    }
    Ok((method, path, headers, body))
}

fn handle(c: &Ctx, mut s: TcpStream) {
    let (code, ct, body) = match read_request(&mut s) {
        Err((code, m)) => (code, "text/plain", m),
        Ok((method, path, headers, body)) => {
            let path = path.split('?').next().unwrap_or("");   // fallback: split always yields a first piece
            let header = |k: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
            let has_secret = header("X-Job-App-Secret").is_some_and(|v| v.len() == c.secret.len() && v.bytes().zip(c.secret.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0);
            match (method.as_str(), path) {
                _ if !has_secret => (403, "text/plain", "forbidden: this add-on answers the workstation's core only".into()),
                // fallback: a POST that does not say it is JSON is answered 415 (a missing type reads as empty and is refused)
                ("POST", _) if !header("Content-Type").is_some_and(|t| t.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json")) => (415, "text/plain", "send application/json".into()),
                ("GET", "/api/key") => (200, "application/json", json!({"key": c.vapid.public}).to_string()),
                ("POST", p) if p.starts_with("/api/") => {
                    let (code, b) = api_post(c, &p[5..], &body, crate::core::when::now());
                    (code, if b.starts_with('{') { "application/json" } else { "text/plain" }, b)
                }
                _ => (404, "text/plain", "not found".into()),
            }
        }
    };
    let _ = s.write_all(&response(code, ct, &body));   // fallback: the client went away; there is nobody to tell
}

/// Serve the API on `listener` until the process ends (one thread per connection).
pub fn serve_api(c: Arc<Ctx>, listener: TcpListener) {
    for conn in listener.incoming() {
        match conn {
            Ok(s) => {
                let c = Arc::clone(&c);
                std::thread::spawn(move || handle(&c, s));
            }
            Err(e) => eprintln!("push: accept failed: {e}"),
        }
    }
}

/// One poll: fetch the status, step the notifier, return the messages to send. `Err` when the status cannot be read.
pub fn poll(n: &mut notify::Notifier, fetch: &dyn Fn() -> Result<Value, String>, now: f64) -> Result<Vec<notify::Msg>, String> {
    let st = fetch()?;
    n.step(&st, now);
    Ok(std::mem::take(&mut n.out))
}

fn fetch_status(core: &str) -> Result<Value, String> {
    let r = ureq::get(&format!("{core}/api/status")).set("X-Not-A-Viewer", "1").timeout(Duration::from_secs(15)).call().map_err(|e| format!("cannot read {core}/api/status: {e}"))?;
    let body = r.into_string().map_err(|e| format!("cannot read the answer of {core}/api/status: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("{core}/api/status is not JSON: {e}"))
}

fn serve() -> Result<(), String> {
    let port: u16 = env("PORT")?.parse().map_err(|e| format!("PORT: {e}"))?;
    let dir = PathBuf::from(env("JOB_APP_STATE")?);
    let core = env("JOB_CORE_URL")?;
    let store = Arc::new(Store::open(&dir).map_err(|e| format!("{e} (run `job _push init` first; apps/push/install.sh does)"))?);
    let ctx = Arc::new(Ctx { vapid: store.vapid()?, contact: store.contact()?, allow_local: std::env::var("JOB_PUSH_ALLOW_LOCAL").is_ok_and(|v| v == "1"), secret: env("JOB_APP_SECRET")?, store: Arc::clone(&store) });
    if ctx.allow_local {
        eprintln!("push: JOB_PUSH_ALLOW_LOCAL=1: subscriptions at http://127.0.0.1 are accepted (a test switch)");
    }
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("cannot listen on 127.0.0.1:{port}: {e}"))?;
    eprintln!("push: serving 127.0.0.1:{port}, state {}, watching {core}, {} subscription(s)", dir.display(), store.count());
    let c2 = Arc::clone(&ctx);
    std::thread::spawn(move || serve_api(c2, listener));
    watch(&ctx, &core)
}

fn watch(ctx: &Arc<Ctx>, core: &str) -> Result<(), String> {
    let mut n = notify::Notifier::new(Arc::clone(&ctx.store));
    let mut last_err: Option<String> = None;
    loop {
        match poll(&mut n, &|| fetch_status(core), crate::core::when::now()) {
            Ok(msgs) => {
                if last_err.take().is_some() {
                    eprintln!("push: the core answers again");
                }
                for m in msgs {
                    let c = Arc::clone(ctx);
                    std::thread::spawn(move || {
                        for s in &m.subs {
                            send_one(&c, s, &m.payload, m.urgency);
                        }
                    });
                }
            }
            Err(e) => {
                if last_err.as_deref() != Some(e.as_str()) {
                    eprintln!("push: {e} (trying again every {POLL_S} s)");
                }
                last_err = Some(e);
            }
        }
        std::thread::sleep(Duration::from_secs(POLL_S));
    }
}
