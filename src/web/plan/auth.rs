//! Is the Claude command line (plan usage's access) signed in? And a sign-in that works from the phone: start `claude auth login`,
//! hand its sign-in link to the page, and feed the code the user pastes back to it (job.py `CliAuth`).

use super::claude::{Claude, Login};
use super::Clock;
use crate::core::fallback;
use crate::core::state::is_shadow;
use regex::bytes::Regex as BytesRegex;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `auth status` is local and free; once every 5 minutes is plenty.
pub const CHECK_S: f64 = 300.0;
/// An unfinished sign-in is dropped after 10 minutes.
pub const FLOW_S: f64 = 600.0;
/// The most output kept while looking for the link and the last message.
const KEEP_BYTES: usize = 20_000;
/// The answer of a shadow-mode server to anything that would start or finish a sign-in.
pub const SHADOW_REFUSAL: &str = "shadow mode: use the live dashboard";

struct Flow {
    gen: u64,
    login: Login,
    url: Option<String>,
    started: f64,
}

struct Inner {
    logged_in: Option<bool>,
    checked: f64,
    flow: Option<Flow>,
    msg: Option<String>,
    next_gen: u64,
    /// Why the last `auth status` check failed and when; cleared by the next good check.
    check_error: Option<(String, f64)>,
}

struct Shared {
    claude: Arc<dyn Claude>,
    clock: Clock,
    inner: Mutex<Inner>,
}

#[derive(Clone)]
pub struct CliAuth(Arc<Shared>);

fn alive(f: &Flow) -> bool {
    match f.login.child.lock().expect("login child lock").try_wait() {
        Ok(None) => true,
        Ok(Some(_)) => false,
        Err(e) => {
            eprintln!("job serve: cli-auth: cannot ask whether the sign-in process runs: {e}");
            false
        }
    }
}

impl CliAuth {
    pub fn new(claude: Arc<dyn Claude>, clock: Clock) -> CliAuth {
        CliAuth(Arc::new(Shared { claude, clock, inner: Mutex::new(Inner { logged_in: None, checked: 0.0, flow: None, msg: None, next_gen: 1, check_error: None }) }))
    }

    /// Is the command line signed in? A reading less than `CHECK_S` old is reused unless `force`. A failed check is logged and counted
    /// and the last answer stays.
    pub fn check(&self, force: bool) -> Option<bool> {
        let s = &self.0;
        if is_shadow() {
            // a preview server starts no `claude` (it can rewrite its own config and refresh its token): nothing is asked
            return s.inner.lock().expect("cli auth lock").logged_in;
        }
        {
            let mut i = s.inner.lock().expect("cli auth lock");
            let now = (s.clock)();
            if !force && now - i.checked < CHECK_S {
                return i.logged_in;
            }
            i.checked = now;
        }
        let answer = s.claude.auth_status().and_then(|text| {
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("`auth status` printed no JSON: {e}"))?;
            let o = v.as_object().ok_or("`auth status` did not print a JSON object")?;
            Ok(o.get("loggedIn").is_some_and(super::util::truthy))
        });
        let mut i = s.inner.lock().expect("cli auth lock");
        match answer {
            Ok(b) => {
                i.logged_in = Some(b);
                i.check_error = None;
            }
            Err(e) => {
                // the last answer stays, but the status says the check failed, so a broken or missing claude is not read as "not asked yet"
                // or as a sign-in that still holds (Python keeps the last answer silently)
                fallback::used("cli-auth status", &e, "the last answer");
                i.check_error = Some((e, (s.clock)()));
            }
        }
        i.logged_in
    }

    /// Start a sign-in (nothing if one started less than `FLOW_S` ago and still runs).
    pub fn start(&self) -> Result<(), String> {
        if is_shadow() {
            return Err(SHADOW_REFUSAL.into());
        }
        let s = &self.0;
        let mut i = s.inner.lock().expect("cli auth lock");
        if let Some(f) = &i.flow {
            if alive(f) && (s.clock)() - f.started < FLOW_S {
                return Ok(());
            }
        }
        drop_flow(&mut i);
        let mut login = s.claude.login()?;
        let out = std::mem::replace(&mut login.out, Box::new(std::io::empty()));
        let gen = i.next_gen;
        i.next_gen += 1;
        let child = Arc::clone(&login.child);
        i.flow = Some(Flow { gen, login, url: None, started: (s.clock)() });
        i.msg = None;
        drop(i);
        let me = self.clone();
        std::thread::Builder::new().name("cli-auth".into()).spawn(move || me.read(gen, out, child)).map_err(|e| format!("cannot start a thread: {e}"))?;
        Ok(())
    }

    /// Reads what the sign-in prints: the link, then the end, then the verdict.
    fn read(&self, gen: u64, mut out: Box<dyn std::io::Read + Send>, child: Arc<Mutex<std::process::Child>>) {
        let re = BytesRegex::new(r"https://[^\s]*oauth/authorize\?[^\s]+").expect("the link pattern is valid");
        let (mut buf, mut chunk) = (Vec::<u8>::new(), [0u8; 4096]);
        loop {
            let n = match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    eprintln!("job serve: cli-auth: reading the sign-in output: {e}");
                    break;
                }
            };
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > KEEP_BYTES {
                buf.drain(..buf.len() - KEEP_BYTES);
            }
            if let Some(m) = re.find(&buf) {
                let mut i = self.0.inner.lock().expect("cli auth lock");
                if let Some(f) = i.flow.as_mut().filter(|f| f.gen == gen && f.url.is_none()) {
                    f.url = Some(String::from_utf8_lossy(m.as_bytes()).into_owned());
                }
            }
        }
        wait_exit(&child, None);
        let text = String::from_utf8_lossy(&buf).into_owned();
        let links = regex::Regex::new(r"https://\S+").expect("the pattern is valid");
        let tail: Vec<String> = super::util::py_splitlines(&links.replace_all(&text, "")).iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let ok = self.check(true) == Some(true);
        let mut i = self.0.inner.lock().expect("cli auth lock");
        if i.flow.as_ref().is_some_and(|f| f.gen == gen) {
            i.flow = None;
            i.msg = Some(if ok {
                "Signed in".to_string()
            } else {
                match tail.last() {
                    Some(l) if !l.is_empty() => l.chars().take(160).collect(),
                    _ => "Sign-in did not finish".to_string(),
                }
            });
        }
    }

    /// The pasted code: `(http status, message)`.
    pub fn submit(&self, code: &Value) -> (u16, String) {
        let s = &self.0;
        // fallback: a code that is no text is read as empty, so the shape check refuses it as Python does
        let code = code.as_str().map_or("", str::trim);
        let shape = regex::Regex::new(r"^[A-Za-z0-9_\-#.~]{8,400}$").expect("the code pattern is valid");
        if !shape.is_match(code) {
            return (400, "That doesn't look like a sign-in code".into());
        }
        if is_shadow() {
            return (409, SHADOW_REFUSAL.into());
        }
        let flow = {
            let i = s.inner.lock().expect("cli auth lock");
            i.flow.as_ref().filter(|f| alive(f)).map(|f| (f.gen, Arc::clone(&f.login.child), Arc::clone(&f.login.stdin)))
        };
        let Some((gen, child, stdin)) = flow else { return (409, "No sign-in in progress: start again".into()) };
        {
            let mut w = stdin.lock().expect("login stdin lock");
            if let Some(w) = w.as_mut() {
                // the process may have exited already: the check below tells whether the sign-in worked
                if let Err(e) = w.write_all(format!("{code}\n").as_bytes()).and_then(|_| w.flush()) {
                    eprintln!("job serve: cli-auth: writing the code: {e}");
                }
            }
        }
        if !wait_exit(&child, Some(Duration::from_secs(60))) {
            return (504, "Claude didn't confirm in time".into());
        }
        for _ in 0..20 {
            // the reader finishes the bookkeeping right after the process ends
            if !s.inner.lock().expect("cli auth lock").flow.as_ref().is_some_and(|f| f.gen == gen) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.check(true) == Some(true) {
            (200, "Signed in".into())
        } else {
            match s.inner.lock().expect("cli auth lock").msg.clone() {
                Some(m) if !m.is_empty() => (502, m),
                _ => (502, "Sign-in failed".into()),
            }
        }
    }

    /// The `cli_auth` block of the status.
    pub fn snapshot(&self) -> Value {
        let s = &self.0;
        let mut i = s.inner.lock().expect("cli auth lock");
        if i.flow.as_ref().is_some_and(|f| alive(f) && (s.clock)() - f.started > FLOW_S) {
            drop_flow(&mut i);
            i.msg = Some("Sign-in timed out".into());
        }
        let on = i.flow.as_ref().filter(|f| alive(f));
        let mut v = json!({"logged_in": i.logged_in, "signing_in": on.is_some(), "url": on.and_then(|f| f.url.clone()), "msg": i.msg});
        if is_shadow() {
            v["preview"] = json!("preview: not run"); // the sign-in check is skipped in a preview, so logged_in stays null
        }
        if let Some((why, t)) = &i.check_error {
            v["error"] = json!({"why": why, "t": t}); // not in Python's block: present only while the last check has failed
        }
        v
    }
}

fn drop_flow(i: &mut Inner) {
    if let Some(f) = i.flow.take() {
        if alive(&f) {
            let mut c = f.login.child.lock().expect("login child lock");
            if let Err(e) = c.kill().and_then(|_| c.wait().map(|_| ())) {
                eprintln!("job serve: cli-auth: cannot stop the sign-in process: {e}");
            }
        }
    }
}

/// Wait for the process to end; false if `limit` passes first.
fn wait_exit(child: &Arc<Mutex<std::process::Child>>, limit: Option<Duration>) -> bool {
    let end = limit.map(|l| Instant::now() + l);
    loop {
        match child.lock().expect("login child lock").try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(e) => {
                eprintln!("job serve: cli-auth: waiting for the sign-in process: {e}");
                return true;
            }
        }
        if end.is_some_and(|e| Instant::now() >= e) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude::ClaudeCli;
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// The stand-in claude of the golden capture (compat/http/make_fixture_state.py STUB_SH), whose answers the golden files record.
    const STUB: &str = include_str!("../../../compat/plan/claude_stub.sh");

    /// An executable written under a temporary name and renamed into place: a file that stays open for writing in another test
    /// thread's fork is "text file busy" when run, a new file is not.
    fn put_exe(path: &std::path::Path, text: &str) {
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, text).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    fn setup(name: &str) -> (CliAuth, PathBuf) {
        let d = crate::core::testutil::scratch(&format!("plan-auth-{name}"));
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let exe = d.join("bin/claude");
        put_exe(&exe, STUB);
        let claude = ClaudeCli { exe: exe.display().to_string(), cwd: d.join("work") };
        (CliAuth::new(Arc::new(claude), super::super::real_clock()), d)
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f() {
            assert!(Instant::now() < end, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_sign_in_flow_gives_the_answers_of_the_golden_files() {
        let (a, d) = setup("flow");
        // 150_cli_auth_code_no_sign_in: 409 "No sign-in in progress: start again"; 148/154: 400 for a code of the wrong shape
        assert_eq!(a.submit(&json!("made-up-code-1234")), (409, "No sign-in in progress: start again".into()));
        for bad in [json!("made-up"), json!("short"), json!(null), json!(12345678), json!("has space in it 123")] {
            assert_eq!(a.submit(&bad), (400, "That doesn't look like a sign-in code".into()), "{bad}");
        }
        // 050_status: logged_in false, nothing else
        assert_eq!(a.check(true), Some(false));
        assert_eq!(a.snapshot(), json!({"logged_in": false, "signing_in": false, "url": null, "msg": null}));
        // 151_cli_auth_start, 152 (again: no second process), then the status shows the link (golden status_signing_in)
        a.start().unwrap();
        a.start().unwrap();
        until("the link", || a.snapshot()["url"].is_string());
        let s = a.snapshot();
        assert_eq!(s["signing_in"], true);
        assert_eq!(s["url"], "https://claude.example.invalid/oauth/authorize?code=true&client_id=fixture");
        // 155_cli_auth_code_failed: 502 with the stub's own message; the status then shows it (status_sign_in_failed)
        assert_eq!(a.submit(&json!("made-up-fail-code-1234")), (502, "made-up sign-in error: the code was refused".into()));
        assert_eq!(a.snapshot(), json!({"logged_in": false, "signing_in": false, "url": null, "msg": "made-up sign-in error: the code was refused"}));
        // 157/159: start again, then a good code: 200 "Signed in"
        a.start().unwrap();
        until("the second link", || a.snapshot()["url"].is_string());
        assert_eq!(a.snapshot()["msg"], Value::Null, "a new sign-in clears the message");
        assert_eq!(a.submit(&json!("  made-up-code-1234 ")), (200, "Signed in".into()));
        assert_eq!(a.snapshot(), json!({"logged_in": true, "signing_in": false, "url": null, "msg": "Signed in"}));
        assert!(d.join("bin/signed_in").exists());
    }

    #[test]
    fn a_check_is_reused_for_five_minutes_and_a_failure_keeps_the_last_answer() {
        let (a, d) = setup("check");
        assert_eq!(a.check(false), Some(false));
        std::fs::write(d.join("bin/signed_in"), "").unwrap();
        assert_eq!(a.check(false), Some(false), "the reading is five minutes old at most");
        assert_eq!(a.check(true), Some(true));
        let before = fallback::count();
        put_exe(&d.join("bin/claude"), "#!/bin/sh\necho not json\n");
        assert_eq!(a.check(true), Some(true), "the last answer stays");
        assert!(fallback::count() > before, "and the failure is counted");
        // the status says the check failed (the block has no `error` key while the checks work)
        let s = a.snapshot();
        assert_eq!(s["logged_in"], true);
        assert!(s["error"]["why"].as_str().unwrap().contains("no JSON"), "{s}");
        assert!(s["error"]["t"].is_f64());
        put_exe(&d.join("bin/claude"), STUB);
        a.check(true);
        assert!(a.snapshot().get("error").is_none(), "a good check clears it");
    }

    #[test]
    fn a_missing_command_is_an_error_not_a_sign_in() {
        let a = CliAuth::new(Arc::new(ClaudeCli { exe: "/nonexistent/claude".into(), cwd: std::env::temp_dir().join("plan-auth-none") }), super::super::real_clock());
        let e = a.start().unwrap_err();
        assert!(e.contains("/nonexistent/claude"), "{e}");
        assert_eq!(a.check(true), None);
    }
}
