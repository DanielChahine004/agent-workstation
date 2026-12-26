//! The helper's state and decisions: whether to hold the port, what each request gets, what the record says. No sockets here.

use crate::http::{self, Req, Resp};
use crate::record::{Kind, Record};
use crate::token::Tokens;
use crate::{page, Linux, Platform, UnixSecs};

/// How long after a tap (or the sign-in start) Linux has to come up before the helper says it did not; the port stays free meanwhile.
pub const START_WAIT: UnixSecs = 60;

/// What a tap asks for. The only action of this version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    StartLinux,
}

/// What the serving loop must do with a request: answer it now, or first close the port and then run the action.
pub enum Outcome {
    Answer(Resp),
    Act(Action, &'static str),
}

pub struct Helper<P: Platform> {
    pub platform: P,
    pub record: Record,
    pub port: u16,
    tokens: Tokens,
    /// The last state read; None before the first read.
    linux: Option<Linux>,
    /// When Linux was last seen to stop.
    since: Option<UnixSecs>,
    /// Set by a tap or the sign-in start: until then the port stays free and a coming-up is ours.
    starting_until: Option<UnixSecs>,
    /// The last problem recorded, so a lasting one is recorded once.
    last_problem: Option<String>,
}

impl<P: Platform> Helper<P> {
    pub fn new(platform: P, record: Record, port: u16) -> Helper<P> {
        Helper { platform, record, port, tokens: Tokens::default(), linux: None, since: None, starting_until: None, last_problem: None }
    }

    fn note(&mut self, now: UnixSecs, kind: Kind, detail: &str) {
        if let Err(e) = self.record.add(now, kind, detail) {
            // the record file could not be written: say so on stderr; the entry is still in memory and on the page
            eprintln!("workstation-helper: {e}");
        }
    }

    /// Records a problem once while it lasts.
    pub fn problem(&mut self, now: UnixSecs, what: String) {
        if self.last_problem.as_deref() != Some(what.as_str()) {
            eprintln!("workstation-helper: {what}");
            self.note(now, Kind::Problem, &what);
            self.last_problem = Some(what);
        }
    }

    pub fn clear_problem(&mut self) {
        self.last_problem = None;
    }

    /// At the helper's start: start Linux if it is down (what the old Startup entry did at each sign-in), and keep the
    /// helper's `wsl.exe` running if it is up. Err: the keeper could not be started (the Startup entry then falls back to the old one).
    pub fn begin(&mut self, now: UnixSecs) -> Result<(), String> {
        self.note(now, Kind::HelperStarted, crate::VERSION);
        let l = self.platform.linux()?;
        self.platform.start_linux()?;
        if l == Linux::Down {
            self.note(now, Kind::SignInStart, "");
            self.starting_until = Some(now + START_WAIT);
        }
        self.linux = Some(l);
        Ok(())
    }

    /// Reads whether Linux runs and records any change. Returns whether the helper should hold the port now.
    pub fn tick(&mut self, now: UnixSecs) -> bool {
        let l = match self.platform.linux() {
            Ok(l) => l,
            Err(e) => {
                // cannot tell whether Linux runs: the port is left free, so the dashboard is never shut out by mistake
                self.problem(now, format!("cannot tell whether Linux runs ({e}); the page is not shown"));
                return false;
            }
        };
        let was = self.linux.replace(l);
        match (was, l) {
            (Some(Linux::Up), Linux::Down) | (None, Linux::Down) => {
                self.since = Some(now);
                if was.is_some() {
                    self.note(now, Kind::LinuxStopped, "");
                }
            }
            (Some(Linux::Down), Linux::Up) => {
                if self.starting_until.take().is_some() {
                    self.note(now, Kind::LinuxUp, "");
                } else {
                    let who = self.platform.recent_starters().join(", ");
                    self.note(now, Kind::StartedElsewhere, &who);
                }
                self.since = None;
            }
            _ => {}
        }
        if let Some(until) = self.starting_until {
            if l == Linux::Down && now >= until {
                self.starting_until = None;
                self.note(now, Kind::StartFailed, &START_WAIT.to_string());
            }
        }
        l == Linux::Down && self.starting_until.is_none()
    }

    /// Runs an action. The serving loop has closed the port before this.
    pub fn act(&mut self, now: UnixSecs, a: Action, device: &str) -> Resp {
        match a {
            Action::StartLinux => {
                self.note(now, Kind::StartTapped, device);
                match self.platform.start_linux() {
                    Ok(()) => {
                        self.starting_until = Some(now + START_WAIT);
                        Resp::new(200, "application/json", r#"{"ok":true}"#)
                    }
                    Err(e) => {
                        self.note(now, Kind::Problem, &format!("Start Linux failed: {e}"));
                        Resp::new(500, "application/json", format!(r#"{{"ok":false,"error":{}}}"#, page::json_str(&e)))
                    }
                }
            }
        }
    }

    /// Answers a request, or names the action a valid tap asks for.
    pub fn answer(&mut self, now: UnixSecs, req: &Req) -> Outcome {
        // fallback: no Host header gives an empty one, which the Host check refuses
        let host = req.header("Host").unwrap_or_default().to_string();
        if !http::host_ok(&host) {
            return Outcome::Answer(Resp::text(421, "workstation-helper: this address is not this PC's"));
        }
        let view = page::View { since: self.since, starting: self.starting_until.is_some(), port: self.port, entries: self.record.last(8) };
        match (req.method.as_str(), req.route()) {
            ("GET", "/winhelp/" | "/winhelp") => match self.tokens.issue(now) {
                Ok(t) => Outcome::Answer(Resp::new(200, "text/html; charset=utf-8", page::render(&view, &t))),
                Err(e) => Outcome::Answer(Resp::text(500, format!("workstation-helper: no token: {e}"))),
            },
            ("GET", "/winhelp/state") => Outcome::Answer(Resp::new(200, "application/json", page::state_json(&view))),
            ("POST", "/winhelp/start") => {
                if let Err(why) = http::action_ok(req) {
                    return Outcome::Answer(Resp::text(403, format!("workstation-helper: refused: {why}")));
                }
                match req.form("token") {
                    Some(t) if self.tokens.take(t, now) => Outcome::Act(Action::StartLinux, http::device(&host)),
                    _ => Outcome::Answer(Resp::text(403, "workstation-helper: refused: the page's token is missing, used or old; reload the page")),
                }
            }
            (_, r) if r.starts_with("/winhelp/") => Outcome::Answer(Resp::text(404, "workstation-helper: no such page")),
            // every other address of the dashboard: 503 (never 2xx, so the dashboard's offline copy never stores this answer)
            ("GET", _) => match self.tokens.issue(now) {
                Ok(t) => Outcome::Answer(Resp::new(503, "text/html; charset=utf-8", page::render(&view, &t))),
                Err(e) => Outcome::Answer(Resp::text(500, format!("workstation-helper: no token: {e}"))),
            },
            _ => Outcome::Answer(Resp::text(503, "workstation-helper: Linux is stopped; the dashboard is not running")),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::record::Record;

    /// A fake system: Linux state set by the test; a start brings Linux up at the next read if `start_works`.
    #[derive(Default)]
    pub struct Fake {
        pub up: bool,
        pub starts: usize,
        pub start_works: bool,
        pub fail_read: bool,
        pub starters: Vec<String>,
    }

    impl Platform for Fake {
        fn linux(&mut self) -> Result<Linux, String> {
            if self.fail_read {
                return Err("test".into());
            }
            Ok(if self.up { Linux::Up } else { Linux::Down })
        }
        fn start_linux(&mut self) -> Result<(), String> {
            self.starts += 1;
            if self.start_works {
                self.up = true;
            }
            Ok(())
        }
        fn recent_starters(&mut self) -> Vec<String> {
            self.starters.clone()
        }
    }

    fn get(path: &str, host: &str) -> Req {
        Req { method: "GET".into(), path: path.into(), headers: vec![("Host".into(), host.into())], body: String::new() }
    }

    fn tap(token: &str) -> Req {
        Req {
            method: "POST".into(),
            path: "/winhelp/start".into(),
            headers: vec![
                ("Host".into(), "localhost:8765".into()),
                ("Origin".into(), "http://localhost:8765".into()),
                ("X-Requested-By".into(), "workstation-helper".into()),
            ],
            body: format!("token={token}"),
        }
    }

    fn token_of(r: &Resp) -> String {
        let i = r.body.find("name=\"token\" value=\"").expect("page has a token") + 20;
        r.body[i..i + 32].to_string()
    }

    #[test]
    fn sign_in_start_then_stop_then_tap() {
        let mut h = Helper::new(Fake { start_works: true, ..Fake::default() }, Record::memory(), 8765);
        h.begin(0).unwrap();
        assert_eq!(h.platform.starts, 1, "sign-in starts Linux, as the old Startup entry did");
        assert!(!h.tick(1), "Linux up: port free");
        h.platform.up = false;
        assert!(h.tick(2), "Linux stopped: hold the port");
        assert_eq!(h.platform.starts, 1, "a stop is never followed by a start without a tap");
        assert!(h.tick(100));
        assert_eq!(h.platform.starts, 1);
        let Outcome::Answer(page) = h.answer(3, &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert_eq!(page.status, 200);
        let Outcome::Act(a, dev) = h.answer(4, &tap(&token_of(&page))) else { panic!("a good tap acts") };
        assert_eq!(dev, "on this PC");
        let r = h.act(4, a, dev);
        assert_eq!(r.status, 200);
        assert_eq!(h.platform.starts, 2);
        assert!(!h.tick(5));
        let kinds: Vec<Kind> = h.record.last(10).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::HelperStarted, Kind::SignInStart, Kind::LinuxUp, Kind::LinuxStopped, Kind::StartTapped, Kind::LinuxUp]);
    }

    #[test]
    fn token_is_one_use_and_checks_hold() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        let Outcome::Answer(page) = h.answer(0, &get("/winhelp/", "localhost:8765")) else { panic!() };
        let t = token_of(&page);
        assert!(matches!(h.answer(1, &tap(&t)), Outcome::Act(..)));
        let Outcome::Answer(r) = h.answer(1, &tap(&t)) else { panic!("a used token must not act") };
        assert_eq!(r.status, 403);
        let mut bad = tap("x");
        bad.headers[1].1 = "http://evil.example".into();
        assert!(matches!(h.answer(1, &bad), Outcome::Answer(Resp { status: 403, .. })));
        assert!(matches!(h.answer(1, &get("/", "evil.example:8765")), Outcome::Answer(Resp { status: 421, .. })));
        assert_eq!(h.platform.starts, 0, "no request starts Linux without the serving loop running the action");
    }

    #[test]
    fn dashboard_paths_get_503_never_2xx() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        for p in ["/", "/index.html", "/api/status", "/map.js", "/sw.js"] {
            let Outcome::Answer(r) = h.answer(0, &get(p, "localhost:8765")) else { panic!() };
            assert_eq!(r.status, 503, "{p}");
        }
    }

    #[test]
    fn started_elsewhere_is_named_and_not_stopped() {
        let mut h = Helper::new(Fake { starters: vec!["Code.exe".into()], ..Fake::default() }, Record::memory(), 8765);
        assert!(h.tick(0));
        h.platform.up = true;
        assert!(!h.tick(1), "Linux started by another program: give the port back");
        let e = h.record.last(1)[0].clone();
        assert_eq!(e.kind, Kind::StartedElsewhere);
        assert_eq!(e.text(), "Linux was started by Code.exe, not from this page");
        assert_eq!(h.platform.starts, 0);
    }

    #[test]
    fn failed_start_is_recorded_and_port_taken_back() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        assert!(h.tick(0));
        h.act(1, Action::StartLinux, "on this PC");
        assert!(!h.tick(2), "port free while Linux starts");
        assert!(h.tick(1 + START_WAIT), "after the wait, the page again");
        assert_eq!(h.record.last(1)[0].kind, Kind::StartFailed);
    }

    #[test]
    fn unreadable_state_frees_the_port() {
        let mut h = Helper::new(Fake { fail_read: true, ..Fake::default() }, Record::memory(), 8765);
        assert!(!h.tick(0));
        assert!(!h.tick(1));
        assert_eq!(h.record.last(10).len(), 1, "a lasting problem is recorded once");
    }
}
