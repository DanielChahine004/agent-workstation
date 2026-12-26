//! The helper's state and decisions: whether to hold the port, what each request gets, what the record says. No sockets here.

use crate::http::{self, Req, Resp};
use crate::record::{Kind, Record};
use crate::token::Tokens;
use crate::{page, Linux, Platform, UnixSecs};

/// How long after a Start request Linux has to come up before the helper says it did not; the port stays free meanwhile.
pub const START_WAIT: UnixSecs = 60;

/// For this long after the helper starts it never holds the port, so at sign-in WSL takes it first (review 3).
pub const SETTLE: UnixSecs = 60;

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
    /// Set by a Start request: until then the port stays free and a coming-up is ours.
    starting_until: Option<UnixSecs>,
    /// The last problem recorded, so a lasting one is recorded once.
    last_problem: Option<String>,
    /// When the helper started (`begin`, or the first `tick`).
    started: Option<UnixSecs>,
    /// "Down" reads in a row; any other read sets it to 0.
    down_reads: u32,
    /// `SETTLE`; tests over real sockets set 0.
    pub settle: UnixSecs,
}

impl<P: Platform> Helper<P> {
    pub fn new(platform: P, record: Record, port: u16) -> Helper<P> {
        Helper { platform, record, port, tokens: Tokens::default(), linux: None, since: None, starting_until: None, last_problem: None, started: None, down_reads: 0, settle: SETTLE }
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

    /// At the helper's start: record it, and nothing else. Starting Linux at sign-in is the job of the Startup entry that keeps WSL
    /// running, which the helper never touches (review 2); the first `tick` reads where Linux stands.
    pub fn begin(&mut self, now: UnixSecs) {
        self.started = Some(now);
        self.note(now, Kind::HelperStarted, crate::VERSION);
    }

    /// Reads whether Linux runs and records any change. Returns whether the helper should hold the port now.
    ///
    /// It fails towards "Linux is up" (review 3): the port is held only on proof that Linux is down, which is two "Down" reads in a
    /// row and at least `settle` seconds after the helper started. A read that fails counts as up. Anything short of proof leaves
    /// the port to the dashboard and changes nothing recorded.
    pub fn tick(&mut self, now: UnixSecs) -> bool {
        let started = *self.started.get_or_insert(now);
        let l = match self.platform.linux() {
            Ok(l) => l,
            Err(e) => {
                self.down_reads = 0;
                self.problem(now, format!("cannot tell whether Linux runs ({e}); the page is not shown"));
                return false;
            }
        };
        self.down_reads = if l == Linux::Down { self.down_reads.saturating_add(1) } else { 0 };
        if l == Linux::Down && (self.down_reads < 2 || now - started < self.settle) {
            return false;
        }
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
    pub fn act(&mut self, now: UnixSecs, a: Action, via: &str) -> Resp {
        match a {
            Action::StartLinux => {
                self.note(now, Kind::StartRequested, via);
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

    /// Answers a request, or names the action a valid Start request asks for.
    pub fn answer(&mut self, now: UnixSecs, req: &Req) -> Outcome {
        // fallback: no Host header gives an empty one, which the Host check refuses
        let host = req.header("Host").unwrap_or_default().to_string();
        if !http::host_ok(&host) {
            return Outcome::Answer(Resp::text(421, "workstation-helper: this address is not this PC's"));
        }
        let view = page::View { since: self.since, starting: self.starting_until.is_some(), port: self.port, entries: self.record.last(8) };
        match (req.method.as_str(), req.route()) {
            ("GET", "/winhelp/" | "/winhelp") => Outcome::Answer(Resp::new(200, "text/html; charset=utf-8", page::render(&view))),
            ("GET", "/winhelp/state") => Outcome::Answer(Resp::new(200, "application/json", page::state_json(&view))),
            ("GET", "/winhelp/record") => Outcome::Answer(Resp::text(200, page::record_text(self.record.all()))),
            // a token only for the page's own script, asked at the moment of the tap (review A3, A4): no other answer issues one
            ("GET", "/winhelp/token") => match http::same_page(req) {
                Err(why) => Outcome::Answer(Resp::text(403, format!("workstation-helper: refused: {why}"))),
                Ok(()) => match self.tokens.issue(now) {
                    Ok(t) => Outcome::Answer(Resp::new(200, "application/json", format!(r#"{{"token":{}}}"#, page::json_str(&t)))),
                    Err(e) => Outcome::Answer(Resp::text(503, format!("workstation-helper: {e}"))),
                },
            },
            ("POST", "/winhelp/start") => {
                if let Err(why) = http::action_ok(req) {
                    return Outcome::Answer(Resp::text(403, format!("workstation-helper: refused: {why}")));
                }
                match req.form("token") {
                    Some(t) if self.tokens.take(t, now) => Outcome::Act(Action::StartLinux, http::via(&host)),
                    _ => Outcome::Answer(Resp::text(403, "workstation-helper: refused: the token is missing, used or old; tap again")),
                }
            }
            (_, r) if r.starts_with("/winhelp/") => Outcome::Answer(Resp::text(404, "workstation-helper: no such page")),
            // every other address of the dashboard: 503 (never 2xx, so the dashboard's offline copy never stores this answer)
            ("GET", _) => Outcome::Answer(Resp::new(503, "text/html; charset=utf-8", page::render(&view))),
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

    /// What the page's script sends for a token: Host, the custom header and same-origin.
    fn token_req(host: &str) -> Req {
        let mut r = get("/winhelp/token", host);
        r.headers.push(("X-Requested-By".into(), "workstation-helper".into()));
        r.headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        r
    }

    fn token<P: Platform>(h: &mut Helper<P>, now: UnixSecs) -> String {
        let Outcome::Answer(r) = h.answer(now, &token_req("localhost:8765")) else { panic!() };
        assert_eq!(r.status, 200, "{}", r.body);
        let i = r.body.find(":\"").expect("a token answer") + 2;
        r.body[i..i + 32].to_string()
    }

    fn tap_on(token: &str, host: &str) -> Req {
        Req {
            method: "POST".into(),
            path: "/winhelp/start".into(),
            headers: vec![("Host".into(), host.into()), ("Origin".into(), format!("http://{host}")), ("X-Requested-By".into(), "workstation-helper".into())],
            body: format!("token={token}"),
        }
    }

    fn tap(token: &str) -> Req {
        tap_on(token, "localhost:8765")
    }

    /// A helper past its settling time, Linux as `f` says, read twice; the next free time is `T`.
    fn settled(f: Fake) -> Helper<Fake> {
        let mut h = Helper::new(f, Record::memory(), 8765);
        h.begin(0);
        h.tick(SETTLE);
        h.tick(SETTLE + 1);
        h
    }
    const T: UnixSecs = SETTLE + 2;

    /// Review 2: the helper starts nothing at its own start, even with Linux down; only a request starts Linux.
    #[test]
    fn the_helper_starts_nothing_by_itself() {
        let mut h = settled(Fake { start_works: true, ..Fake::default() });
        assert!(h.tick(T), "Linux down, proven: hold the port");
        assert!(h.tick(T + 100));
        assert_eq!(h.platform.starts, 0, "neither the start nor time starts Linux");
        let t = token(&mut h, T + 101);
        let Outcome::Act(a, via) = h.answer(T + 101, &tap(&t)) else { panic!("a good request acts") };
        assert_eq!(h.act(T + 101, a, via).status, 200);
        assert_eq!(h.platform.starts, 1);
        assert!(!h.tick(T + 102));
        let kinds: Vec<Kind> = h.record.last(10).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::HelperStarted, Kind::StartRequested, Kind::LinuxUp]);
    }

    #[test]
    fn stop_then_request() {
        let mut h = settled(Fake { up: true, start_works: true, ..Fake::default() });
        assert!(!h.tick(T), "Linux up: port free");
        h.platform.up = false;
        assert!(!h.tick(T + 1), "one Down read is no proof");
        assert!(h.tick(T + 2), "Linux stopped: hold the port");
        assert_eq!(h.platform.starts, 0, "a stop is never followed by a start without a request");
        let t = token(&mut h, T + 3);
        let Outcome::Act(a, via) = h.answer(T + 4, &tap(&t)) else { panic!("a good request acts") };
        assert_eq!(via, "from this PC");
        assert_eq!(h.act(T + 4, a, via).status, 200);
        assert_eq!(h.platform.starts, 1);
        assert!(!h.tick(T + 5));
        let kinds: Vec<Kind> = h.record.last(10).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::HelperStarted, Kind::LinuxStopped, Kind::StartRequested, Kind::LinuxUp]);
    }

    /// Review 3: never in the first `SETTLE` seconds, so at sign-in WSL takes the port first.
    #[test]
    fn nothing_is_held_in_the_first_minute() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.begin(1000);
        for s in 0..SETTLE {
            assert!(!h.tick(1000 + s), "held {s} s after the start");
        }
        assert!(h.tick(1000 + SETTLE));
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        assert!(!h.tick(5), "without begin, the first read starts the clock");
        assert!(h.tick(5 + SETTLE));
    }

    /// Review 3: two Down reads in a row, and anything else in between starts the count again.
    #[test]
    fn down_needs_two_reads_in_a_row() {
        let mut h = settled(Fake { up: true, ..Fake::default() });
        for (i, (up, fail, held)) in [(false, false, false), (true, false, false), (false, false, false), (false, true, false), (false, false, false), (false, false, true)].into_iter().enumerate() {
            h.platform.up = up;
            h.platform.fail_read = fail;
            assert_eq!(h.tick(T + i as UnixSecs), held, "read {i}");
        }
    }

    /// Review A1: the record says what is known (requested, and through which address), never that a person tapped.
    #[test]
    fn the_record_says_requested_and_the_address_never_tapped() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        let t = token(&mut h, 0);
        let Outcome::Act(a, via) = h.answer(0, &tap_on(&t, "pc.example.ts.net:8443")) else { panic!() };
        h.act(0, a, via);
        let text = h.record.last(1)[0].text();
        assert_eq!(text, "Start Linux requested over the private network (Tailscale)");
        assert!(!text.contains("tap") && !text.contains("phone"), "{text}");
    }

    #[test]
    fn token_is_one_use_and_checks_hold() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        let t = token(&mut h, 0);
        assert!(matches!(h.answer(1, &tap(&t)), Outcome::Act(..)));
        let Outcome::Answer(r) = h.answer(1, &tap(&t)) else { panic!("a used token must not act") };
        assert_eq!(r.status, 403);
        let mut bad = tap("x");
        bad.headers[1].1 = "http://evil.example".into();
        assert!(matches!(h.answer(1, &bad), Outcome::Answer(Resp { status: 403, .. })));
        assert!(matches!(h.answer(1, &get("/", "evil.example:8765")), Outcome::Answer(Resp { status: 421, .. })));
        assert_eq!(h.platform.starts, 0, "no request starts Linux without the serving loop running the action");
    }

    /// Review A3: a page open for an hour still starts Linux at the first tap, because the token is fetched at the tap.
    #[test]
    fn a_page_open_for_an_hour_still_works() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        let Outcome::Answer(page) = h.answer(0, &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(!page.body.contains("name=\"token\""), "the page itself carries no token");
        let t = token(&mut h, 3600);
        assert!(matches!(h.answer(3601, &tap(&t)), Outcome::Act(..)));
    }

    /// Review A4: ordinary GETs (any page, any picture, from any site) issue no token, so they cannot push out a tap's token.
    #[test]
    fn ordinary_gets_issue_no_token_and_cannot_evict_one() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(0);
        let t = token(&mut h, 0);
        for i in 0..200 {
            h.answer(0, &get(if i % 2 == 0 { "/x.png" } else { "/winhelp/" }, "localhost:8765"));
        }
        let mut cross = token_req("localhost:8765");
        cross.headers[2].1 = "cross-site".into();
        for _ in 0..200 {
            assert!(matches!(h.answer(0, &cross), Outcome::Answer(Resp { status: 403, .. })), "a cross-site request gets no token");
        }
        let mut bare = get("/winhelp/token", "localhost:8765");
        bare.headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        assert!(matches!(h.answer(0, &bare), Outcome::Answer(Resp { status: 403, .. })), "no custom header, no token");
        assert!(matches!(h.answer(1, &tap(&t)), Outcome::Act(..)), "the tap's token survived");
    }

    /// Review A6: the page links to the kept record, and the record route lists more than the page's last 8.
    #[test]
    fn the_whole_record_is_readable() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        for i in 0..20 {
            h.problem(i, format!("problem {i}"));
        }
        h.tick(30);
        let Outcome::Answer(r) = h.answer(30, &get("/winhelp/record", "localhost:8765")) else { panic!() };
        assert_eq!(r.status, 200);
        assert!(r.body.contains("problem 0") && r.body.contains("problem 19"), "{}", r.body);
        let Outcome::Answer(p) = h.answer(30, &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains("href=\"/winhelp/record\""));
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
        let mut h = settled(Fake { starters: vec!["Code.exe".into()], ..Fake::default() });
        assert!(h.tick(T));
        h.platform.up = true;
        assert!(!h.tick(T + 1), "Linux started by another program: give the port back");
        let e = h.record.last(1)[0].clone();
        assert_eq!(e.kind, Kind::StartedElsewhere);
        assert_eq!(e.text(), "Linux was started by Code.exe, not from this page");
        assert_eq!(h.platform.starts, 0);
    }

    #[test]
    fn failed_start_is_recorded_and_port_taken_back() {
        let mut h = settled(Fake::default());
        assert!(h.tick(T));
        h.act(T + 1, Action::StartLinux, "from this PC");
        assert!(!h.tick(T + 2), "port free while Linux starts");
        assert!(h.tick(T + 1 + START_WAIT), "after the wait, the page again");
        assert_eq!(h.record.last(1)[0].kind, Kind::StartFailed);
    }

    /// Review 3: a read that fails counts as up: the port is let go even while it was held.
    #[test]
    fn unreadable_state_frees_the_port() {
        let mut h = settled(Fake::default());
        assert!(h.tick(T));
        h.platform.fail_read = true;
        assert!(!h.tick(T + 1));
        assert!(!h.tick(T + 2));
        let problems = h.record.all().iter().filter(|e| e.kind == Kind::Problem).count();
        assert_eq!(problems, 1, "a lasting problem is recorded once");
    }
}
