//! The helper's state and decisions: whether to hold the port, what each request gets, what the record says. No sockets here.

use crate::http::{self, Req, Resp};
use crate::record::{Entry, Kind, Record};
use crate::token::Tokens;
use crate::{page, Linux, Mono, Now, Platform, UnixSecs};
use std::time::Instant;

/// How long after a Start request Linux has to come up before the helper says it did not; the port stays free meanwhile.
pub const START_WAIT: u64 = 60;

/// For this long after the helper starts, and after a failed Start, it never holds the port, so WSL takes it first (reviews 3, 4).
pub const SETTLE: u64 = 60;

/// What a tap asks for. The only action of this version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    StartLinux,
}

/// The class of a failed Start, from the text the system gave: the only part of it a client or the record is told (server review 1).
pub fn reason_class(full: &str) -> &'static str {
    let t = full.to_lowercase();
    if t.contains("access is denied") || t.contains("os error 5)") || t.contains("permission denied") {
        "Windows refused the start"
    } else if t.contains("cannot find the file") || t.contains("os error 2)") || t.contains("os error 3)") || t.contains("not found") {
        "wsl.exe not found"
    } else if t.contains("timed out") || t.contains("os error 10060)") {
        "timed out"
    } else {
        "other error"
    }
}

/// What the serving loop must do with a request: answer it now, or first close the port and then run the action.
pub enum Outcome {
    Answer(Resp),
    Act(Action, String),
}

pub struct Helper<P: Platform> {
    pub platform: P,
    pub record: Record,
    pub port: u16,
    tokens: Tokens,
    /// The last state read; None before the first read.
    linux: Option<Linux>,
    /// When Linux was last seen to stop (the first of the Down reads that proved it), on the wall clock, for the page.
    since: Option<UnixSecs>,
    /// Linux was already down at the helper's first proof, so it stopped before `since`, not at it.
    since_before: bool,
    /// The wall time of the first Down read in the present run of them.
    first_down: Option<UnixSecs>,
    /// Set by a Start request: until then the port stays free and a coming-up is ours.
    starting_until: Option<Mono>,
    /// The last problem recorded, so a lasting one is recorded once.
    last_problem: Option<String>,
    /// When the settling time began: the helper's start (`begin`, or the first `tick`), or the last failed Start.
    settle_from: Option<Mono>,
    /// "Down" reads in a row; any other read sets it to 0.
    down_reads: u32,
    /// `SETTLE`; tests over real sockets set 0.
    pub settle: u64,
    /// What the last `tick` said: a Start request is acted on only while the port is held (review 4, 3).
    held: bool,
    /// The origin of this helper's monotonic clock (`now`).
    origin: Instant,
}

impl<P: Platform> Helper<P> {
    pub fn new(platform: P, record: Record, port: u16) -> Helper<P> {
        Helper {
            platform,
            record,
            port,
            tokens: Tokens::default(),
            linux: None,
            since: None,
            since_before: false,
            first_down: None,
            starting_until: None,
            last_problem: None,
            settle_from: None,
            down_reads: 0,
            settle: SETTLE,
            held: false,
            origin: Instant::now(),
        }
    }

    /// Both clocks now: the wall clock for the record and the page, this helper's monotonic clock for every duration (review 4).
    pub fn now(&self) -> Now {
        Now { wall: crate::now(), mono: Mono::since(self.origin) }
    }

    fn note(&mut self, wall: UnixSecs, kind: Kind, detail: &str) {
        if let Err(e) = self.record.add(wall, kind, detail) {
            // the record file could not be written: say so on stderr; the entry is still in memory and on the page
            eprintln!("workstation-helper: {e}");
        }
    }

    /// Records a problem once while it lasts. `what` is the text the record and the page show; `full` (an OS error, a path) goes only
    /// to the helper's own log, never into anything served (server review 1).
    pub fn problem(&mut self, wall: UnixSecs, what: &str, full: &str) {
        let key = format!("{what}\n{full}");
        if self.last_problem.as_deref() != Some(key.as_str()) {
            eprintln!("workstation-helper: {what}: {full}");
            self.note(wall, Kind::Problem, what);
            self.last_problem = Some(key);
        }
    }

    pub fn clear_problem(&mut self) {
        self.last_problem = None;
    }

    /// At the helper's start: record it, and nothing else. Starting Linux at sign-in is the job of the Startup entry that keeps WSL
    /// running, which the helper never touches (review 2); the first `tick` reads where Linux stands.
    pub fn begin(&mut self, now: Now) {
        self.settle_from = Some(now.mono);
        self.note(now.wall, Kind::HelperStarted, crate::VERSION);
    }

    /// Reads whether Linux runs and records any change. Returns whether the helper should hold the port now.
    ///
    /// It fails towards "Linux is up" (review 3): the port is held only on proof that Linux is down, which is two "Down" reads in a
    /// row and at least `settle` seconds (monotonic) after the helper started or a Start failed. A read that fails counts as up.
    /// Anything short of proof leaves the port to the dashboard and changes nothing recorded.
    pub fn tick(&mut self, now: Now) -> bool {
        self.held = self.decide(now);
        self.held
    }

    fn decide(&mut self, now: Now) -> bool {
        let from = *self.settle_from.get_or_insert(now.mono);
        let l = match self.platform.linux() {
            Ok(l) => l,
            Err(e) => {
                self.down_reads = 0;
                self.first_down = None;
                self.problem(now.wall, "cannot tell whether Linux runs; the page is not shown", &e);
                return false;
            }
        };
        if l == Linux::Down {
            self.down_reads = self.down_reads.saturating_add(1);
            self.first_down.get_or_insert(now.wall);
        } else {
            self.down_reads = 0;
            self.first_down = None;
        }
        if l == Linux::Down && (self.down_reads < 2 || now.mono.secs_after(from) < self.settle) {
            return false;
        }
        let was = self.linux.replace(l);
        match (was, l) {
            (Some(Linux::Up), Linux::Down) | (None, Linux::Down) => {
                self.since = self.first_down;
                self.since_before = was.is_none();
                if was.is_some() {
                    self.note(now.wall, Kind::LinuxStopped, "");
                }
            }
            (Some(Linux::Down), Linux::Up) => {
                if self.starting_until.take().is_some() {
                    self.note(now.wall, Kind::LinuxUp, "");
                } else {
                    let who = self.platform.recent_starters().join(", ");
                    self.note(now.wall, Kind::StartedElsewhere, &who);
                }
                self.since = None;
            }
            _ => {}
        }
        if let Some(until) = self.starting_until {
            if l == Linux::Down && now.mono >= until {
                self.starting_until = None;
                self.note(now.wall, Kind::StartFailed, &START_WAIT.to_string());
                // review 4: the page returns only on the same proof as at the start: the settling time again, then two fresh reads
                self.settle_from = Some(now.mono);
                self.down_reads = 0;
                self.first_down = None;
                return false;
            }
        }
        l == Linux::Down && self.starting_until.is_none()
    }

    /// Runs an action. The serving loop has closed the port and the other connections before this.
    pub fn act(&mut self, now: Now, a: Action, via: impl AsRef<str>) -> Resp {
        let via = via.as_ref();
        match a {
            Action::StartLinux => {
                self.note(now.wall, Kind::StartRequested, via);
                self.held = false;
                match self.platform.start_linux() {
                    Ok(said) => {
                        if let Some(s) = said {
                            self.note(now.wall, Kind::Problem, &s);
                        }
                        self.starting_until = Some(now.mono.plus(START_WAIT));
                        // the line the record keeps for this request, in its own words, so the page lists it at once
                        let line = Entry { at: now.wall, kind: Kind::StartRequested, detail: via.into() }.text();
                        Resp::new(200, "application/json", format!(r#"{{"ok":true,"at":{},"line":{}}}"#, now.wall, page::json_str(&line)))
                    }
                    Err(e) => {
                        // the full text goes to the log only; the record and the client get its class (server review 1)
                        let class = reason_class(&e);
                        self.note(now.wall, Kind::Problem, &format!("Start Linux failed: {class}"));
                        eprintln!("workstation-helper: Start Linux failed: {e}");
                        // server review 2: Linux is still down, so the next tick holds the port again at once (the proof of "down" stands)
                        Resp::new(500, "application/json", format!(r#"{{"ok":false,"error":{}}}"#, page::json_str(&format!("Linux could not be started: {class}"))))
                    }
                }
            }
        }
    }

    /// Answers a request, or names the action a valid Start request asks for.
    pub fn answer(&mut self, now: Now, req: &Req) -> Outcome {
        // fallback: no Host header gives an empty one, which the Host check refuses
        let host = req.header("Host").unwrap_or_default().to_string();
        if !http::host_ok(&host) {
            return Outcome::Answer(Resp::text(421, "workstation-helper: this address is not this PC's"));
        }
        let view = page::View { since: self.since, since_before: self.since_before, starting: self.starting_until.is_some(), port: self.port, entries: self.record.last(8) };
        match (req.method.as_str(), req.route()) {
            ("GET", "/winhelp/" | "/winhelp") => Outcome::Answer(Resp::new(200, "text/html; charset=utf-8", page::render(&view))),
            ("GET", "/winhelp/state") => Outcome::Answer(Resp::new(200, "application/json", page::state_json(&view))),
            ("GET", "/winhelp/record") => Outcome::Answer(Resp::new(200, "text/html; charset=utf-8", page::record_page(self.record.all()))),
            // a token only for the page's own script, asked at the moment of the tap (review A3, A4): no other answer issues one
            ("GET", "/winhelp/token") => match http::same_page(req) {
                Err(why) => Outcome::Answer(Resp::text(403, format!("workstation-helper: refused: {why}"))),
                Ok(()) => match self.tokens.issue(now.mono) {
                    Ok(t) => Outcome::Answer(Resp::new(200, "application/json", format!(r#"{{"token":{}}}"#, page::json_str(&t)))),
                    Err(e) => {
                        eprintln!("workstation-helper: no token could be issued: {e}");
                        Outcome::Answer(Resp::text(503, "workstation-helper: no token could be issued; try again"))
                    }
                },
            },
            ("POST", "/winhelp/start") => {
                if let Err(why) = http::action_ok(req) {
                    return Outcome::Answer(Resp::text(403, format!("workstation-helper: refused: {why}")));
                }
                if !self.held {
                    // review 4, 3: a request that reaches the helper after it let the port go (Linux up, or a start under way) does nothing
                    return Outcome::Answer(Resp::text(409, "workstation-helper: refused: Linux is not stopped (it runs, or a start is under way); nothing was done"));
                }
                match req.form("token") {
                    Some(t) if self.tokens.take(t, now.mono) => Outcome::Act(Action::StartLinux, http::via(req)),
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A fake system: Linux state set by the test (or through `shared_up`, from another thread); a start brings Linux up at the next
    /// read if `start_works`.
    #[derive(Default)]
    pub struct Fake {
        pub up: bool,
        pub shared_up: Option<Arc<AtomicBool>>,
        pub starts: usize,
        pub start_works: bool,
        pub start_says: Option<String>,
        pub start_fails: bool,
        /// The text of a failed start (an OS error, as Windows words it); `start_fails` alone gives a plain one.
        pub start_error: Option<String>,
        pub fail_read: bool,
        pub starters: Vec<String>,
    }

    impl Platform for Fake {
        fn linux(&mut self) -> Result<Linux, String> {
            if self.fail_read {
                return Err("Access is denied. (os error 5)".into());
            }
            let up = self.up || self.shared_up.as_ref().is_some_and(|s| s.load(Ordering::SeqCst));
            Ok(if up { Linux::Up } else { Linux::Down })
        }
        fn start_linux(&mut self) -> Result<Option<String>, String> {
            self.starts += 1;
            if let Some(e) = &self.start_error {
                return Err(e.clone());
            }
            if self.start_fails {
                return Err("wsl.exe cannot be started (test)".into());
            }
            if self.start_works {
                self.up = true;
            }
            Ok(self.start_says.clone())
        }
        fn recent_starters(&mut self) -> Vec<String> {
            self.starters.clone()
        }
    }

    /// A moment `s` seconds in, the same on both clocks.
    pub fn at(s: u64) -> Now {
        Now { wall: s as UnixSecs, mono: Mono::at(s) }
    }

    fn get(path: &str, host: &str) -> Req {
        Req { method: "GET".into(), path: path.into(), headers: vec![("Host".into(), host.into())], body: String::new(), ..Req::default() }
    }

    /// What the page's script sends for a token: Host, the custom header and same-origin.
    fn token_req(host: &str) -> Req {
        let mut r = get("/winhelp/token", host);
        r.headers.push(("X-Requested-By".into(), "workstation-helper".into()));
        r.headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        r
    }

    fn token<P: Platform>(h: &mut Helper<P>, s: u64) -> String {
        let Outcome::Answer(r) = h.answer(at(s), &token_req("localhost:8765")) else { panic!() };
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
            ..Req::default()
        }
    }

    fn tap(token: &str) -> Req {
        tap_on(token, "localhost:8765")
    }

    /// A helper past its settling time, Linux as `f` says, read twice; the next free time is `T`.
    fn settled(f: Fake) -> Helper<Fake> {
        let mut h = Helper::new(f, Record::memory(), 8765);
        h.begin(at(0));
        h.tick(at(SETTLE));
        h.tick(at(SETTLE + 1));
        h
    }
    const T: u64 = SETTLE + 2;

    /// A settled helper holding the port (Linux down).
    fn holding() -> Helper<Fake> {
        let mut h = settled(Fake::default());
        assert!(h.tick(at(T)));
        h
    }

    /// Review 2: the helper starts nothing at its own start, even with Linux down; only a request starts Linux.
    #[test]
    fn the_helper_starts_nothing_by_itself() {
        let mut h = settled(Fake { start_works: true, ..Fake::default() });
        assert!(h.tick(at(T)), "Linux down, proven: hold the port");
        assert!(h.tick(at(T + 100)));
        assert_eq!(h.platform.starts, 0, "neither the start nor time starts Linux");
        let t = token(&mut h, T + 101);
        let Outcome::Act(a, via) = h.answer(at(T + 101), &tap(&t)) else { panic!("a good request acts") };
        assert_eq!(h.act(at(T + 101), a, via).status, 200);
        assert_eq!(h.platform.starts, 1);
        assert!(!h.tick(at(T + 102)));
        let kinds: Vec<Kind> = h.record.last(10).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::HelperStarted, Kind::StartRequested, Kind::LinuxUp]);
    }

    #[test]
    fn stop_then_request() {
        let mut h = settled(Fake { up: true, start_works: true, ..Fake::default() });
        assert!(!h.tick(at(T)), "Linux up: port free");
        h.platform.up = false;
        assert!(!h.tick(at(T + 1)), "one Down read is no proof");
        assert!(h.tick(at(T + 2)), "Linux stopped: hold the port");
        assert_eq!(h.platform.starts, 0, "a stop is never followed by a start without a request");
        let Outcome::Answer(p) = h.answer(at(T + 3), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains(&format!(r#"<small class="mono">Linux stopped at</small><b class="mono"><time data-t="{}">"#, T + 1)), "the stop is the first Down read: {}", p.body);
        let t = token(&mut h, T + 3);
        let Outcome::Act(a, via) = h.answer(at(T + 4), &tap(&t)) else { panic!("a good request acts") };
        assert_eq!(via, "from this PC");
        assert_eq!(h.act(at(T + 4), a, via).status, 200);
        assert_eq!(h.platform.starts, 1);
        assert!(!h.tick(at(T + 5)));
        let kinds: Vec<Kind> = h.record.last(10).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::HelperStarted, Kind::LinuxStopped, Kind::StartRequested, Kind::LinuxUp]);
    }

    /// Review 4, 5: Linux already down when the helper came: the page says "stopped before" the first read, not at the proof.
    #[test]
    fn a_stop_before_the_helper_is_shown_as_before() {
        let mut h = holding();
        let Outcome::Answer(p) = h.answer(at(T), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains(&format!(r#"Linux stopped: time unknown, before <span data-t="{SETTLE}" data-when="today">"#)), "{}", p.body);
        assert!(p.body.contains("(when this helper started)"), "{}", p.body);
    }

    /// Review 3: never in the first `SETTLE` seconds, so at sign-in WSL takes the port first.
    #[test]
    fn nothing_is_held_in_the_first_minute() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.begin(at(1000));
        for s in 0..SETTLE {
            assert!(!h.tick(at(1000 + s)), "held {s} s after the start");
        }
        assert!(h.tick(at(1000 + SETTLE)));
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        assert!(!h.tick(at(5)), "without begin, the first read starts the clock");
        assert!(h.tick(at(5 + SETTLE)));
    }

    /// Review 4, 2: the waits are on the monotonic clock: moving the PC's clock an hour either way moves none of them.
    #[test]
    fn a_clock_change_moves_no_wait() {
        let hour = 3600;
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.begin(Now { wall: 10_000, mono: Mono::at(0) });
        assert!(!h.tick(Now { wall: 10_000 + hour, mono: Mono::at(1) }), "clock +1 h just after the start: still settling");
        assert!(!h.tick(Now { wall: 10_000 + hour, mono: Mono::at(2) }), "two reads, but not a minute");
        assert!(h.tick(Now { wall: 10_000 - hour, mono: Mono::at(SETTLE) }), "clock -1 h: held after a minute all the same");
        h.held = true;
        h.act(Now { wall: 10_000 - hour, mono: Mono::at(SETTLE + 1) }, Action::StartLinux, "from this PC");
        assert!(!h.tick(Now { wall: 10_000 - 2 * hour, mono: Mono::at(SETTLE + START_WAIT) }), "start still under way");
        assert!(!h.tick(Now { wall: 10_000 - 2 * hour, mono: Mono::at(SETTLE + 1 + START_WAIT) }), "start failed: settling again");
        assert_eq!(h.record.last(1)[0].kind, Kind::StartFailed, "the start wait ended on time though the clock went back");
        let back = 2 * SETTLE + 1 + START_WAIT;
        assert!(!h.tick(Now { wall: 0, mono: Mono::at(back - 1) }));
        assert!(h.tick(Now { wall: 0, mono: Mono::at(back) }), "the page returns a minute after the failed start, by the monotonic clock");
    }

    /// Review 3: two Down reads in a row, and anything else in between starts the count again.
    #[test]
    fn down_needs_two_reads_in_a_row() {
        let mut h = settled(Fake { up: true, ..Fake::default() });
        for (i, (up, fail, held)) in [(false, false, false), (true, false, false), (false, false, false), (false, true, false), (false, false, false), (false, false, true)].into_iter().enumerate() {
            h.platform.up = up;
            h.platform.fail_read = fail;
            assert_eq!(h.tick(at(T + i as u64)), held, "read {i}");
        }
    }

    /// Review A1: the record says what is known (requested, and through which address), never that a person tapped.
    #[test]
    fn the_record_says_requested_and_the_address_never_tapped() {
        let mut h = holding();
        let t = token(&mut h, T);
        let Outcome::Act(a, via) = h.answer(at(T), &tap_on(&t, "pc.example.ts.net:8443")) else { panic!() };
        h.act(at(T), a, via);
        let text = h.record.last(1)[0].text();
        assert_eq!(text, "Start asked over the private network (Tailscale)");
        assert!(!text.contains("tap") && !text.contains("phone"), "{text}");
    }

    /// Round 3, 6 and server review 3: a request over Tailscale names the address the request claimed, only when the TCP peer is
    /// loopback (what tailscale serve uses); a program that is not local cannot set it.
    #[test]
    fn the_record_line_names_the_tailscale_address_as_reported() {
        let ask = |xff: &str, loopback: bool| {
            let mut h = holding();
            let t = token(&mut h, T);
            let mut r = tap_on(&t, "pc.example.ts.net:8443");
            r.headers.push(("X-Forwarded-For".into(), xff.into()));
            r.peer_loopback = loopback;
            let Outcome::Act(a, via) = h.answer(at(T), &r) else { panic!() };
            h.act(at(T), a, via);
            h.record.last(1)[0].text()
        };
        assert_eq!(ask("100.64.1.2", true), "Start asked from 100.64.1.2 (as the request claimed)");
        assert_eq!(ask("100.64.1.2", false), "Start asked over the private network (Tailscale)", "not from loopback: not read");
        assert_eq!(ask("<b>x</b>", true), "Start asked through a Tailscale name (as the request claimed)", "not an IP address: not recorded");
    }

    /// Page fix 1: Linux seen up and then down gives "stopped at" the first Down read; Linux down at the helper's first proof gives "before".
    #[test]
    fn the_stop_time_is_at_only_when_the_helper_saw_it() {
        let mut h = settled(Fake { up: true, ..Fake::default() });
        assert!(!h.tick(at(T)));
        h.platform.up = false;
        h.tick(at(T + 1));
        assert!(h.tick(at(T + 2)));
        let Outcome::Answer(p) = h.answer(at(T + 3), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains(&format!(r#"<small class="mono">Linux stopped at</small><b class="mono"><time data-t="{}">"#, T + 1)), "{}", p.body);
        assert!(!p.body.contains("Linux stopped: time unknown"), "{}", p.body);
        let mut h = holding();
        let Outcome::Answer(p) = h.answer(at(T), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains("Linux stopped: time unknown, before") && p.body.contains("(when this helper started)"), "{}", p.body);
    }

    /// Page fix 2: the answer to a Start request carries the line the record writes for it, and when, so the page lists it at once.
    #[test]
    fn a_start_answer_carries_its_record_line() {
        let mut h = holding();
        let r = h.act(at(T + 7), Action::StartLinux, "from this PC");
        assert_eq!(r.body, format!(r#"{{"ok":true,"at":{},"line":"Start asked from this PC"}}"#, T + 7));
        assert_eq!(h.record.last(1)[0].text(), "Start asked from this PC", "the record writes the same text");
        let mut h = holding();
        let t = token(&mut h, T);
        let Outcome::Act(a, via) = h.answer(at(T), &tap_on(&t, "pc.example.ts.net:8443")) else { panic!() };
        let r = h.act(at(T + 1), a, via);
        assert!(r.body.contains(r#""line":"Start asked over the private network (Tailscale)""#), "{}", r.body);
    }

    /// Page fix 4: the record route is a page for a phone (HTML, a Back link), not epoch seconds in plain text.
    #[test]
    fn the_record_route_is_a_page() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.problem(951_782_400, "a <problem>", "full text");
        let Outcome::Answer(r) = h.answer(at(30), &get("/winhelp/record", "localhost:8765")) else { panic!() };
        assert_eq!((r.status, r.content_type), (200, "text/html; charset=utf-8"));
        assert!(r.body.contains(r#"href="/" class="back""#) && r.body.contains("a &lt;problem&gt;"), "{}", r.body);
        assert!(!r.body.contains("951782400\t"), "{}", r.body);
    }

    #[test]
    fn token_is_one_use_and_checks_hold() {
        let mut h = holding();
        let t = token(&mut h, T);
        assert!(matches!(h.answer(at(T + 1), &tap(&t)), Outcome::Act(..)));
        let Outcome::Answer(r) = h.answer(at(T + 1), &tap(&t)) else { panic!("a used token must not act") };
        assert_eq!(r.status, 403);
        let mut bad = tap("x");
        bad.headers[1].1 = "http://evil.example".into();
        assert!(matches!(h.answer(at(T + 1), &bad), Outcome::Answer(Resp { status: 403, .. })));
        assert!(matches!(h.answer(at(T + 1), &get("/", "evil.example:8765")), Outcome::Answer(Resp { status: 421, .. })));
        assert_eq!(h.platform.starts, 0, "no request starts Linux without the serving loop running the action");
    }

    /// Review 4, 3: a Start that reaches the helper while it does not hold the port (Linux up, or already starting) does nothing.
    #[test]
    fn a_start_while_the_port_is_not_held_is_refused() {
        let mut h = settled(Fake { up: true, ..Fake::default() });
        assert!(!h.tick(at(T)));
        let t = token(&mut h, T);
        let Outcome::Answer(r) = h.answer(at(T), &tap(&t)) else { panic!("Linux up: a Start must not act") };
        assert_eq!(r.status, 409, "{}", r.body);
        let mut h = holding();
        let t = token(&mut h, T);
        let Outcome::Act(a, via) = h.answer(at(T), &tap(&t)) else { panic!() };
        h.act(at(T), a, via);
        let t = token(&mut h, T + 1);
        assert!(matches!(h.answer(at(T + 1), &tap(&t)), Outcome::Answer(Resp { status: 409, .. })), "a second Start while the first runs does nothing");
        assert_eq!(h.platform.starts, 1);
    }

    /// Review 4, 4: what the platform says about a start (an earlier wsl.exe still hanging) goes into the record.
    #[test]
    fn what_a_start_says_is_recorded() {
        let mut h = holding();
        h.platform.start_says = Some("an earlier wsl.exe is still running".into());
        h.act(at(T), Action::StartLinux, "from this PC");
        let texts: Vec<String> = h.record.last(2).iter().map(|e| e.text()).collect();
        assert_eq!(texts[1], "an earlier wsl.exe is still running", "{texts:?}");
    }

    /// Review A3: a page open for an hour still starts Linux at the first tap, because the token is fetched at the tap.
    #[test]
    fn a_page_open_for_an_hour_still_works() {
        let mut h = holding();
        let Outcome::Answer(page) = h.answer(at(T), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(!page.body.contains("name=\"token\""), "the page itself carries no token");
        let t = token(&mut h, 3600);
        assert!(matches!(h.answer(at(3601), &tap(&t)), Outcome::Act(..)));
    }

    /// Review A4: ordinary GETs (any page, any picture, from any site) issue no token, so they cannot push out a tap's token.
    #[test]
    fn ordinary_gets_issue_no_token_and_cannot_evict_one() {
        let mut h = holding();
        let t = token(&mut h, T);
        for i in 0..200 {
            h.answer(at(T), &get(if i % 2 == 0 { "/x.png" } else { "/winhelp/" }, "localhost:8765"));
        }
        let mut cross = token_req("localhost:8765");
        cross.headers[2].1 = "cross-site".into();
        for _ in 0..200 {
            assert!(matches!(h.answer(at(T), &cross), Outcome::Answer(Resp { status: 403, .. })), "a cross-site request gets no token");
        }
        let mut bare = get("/winhelp/token", "localhost:8765");
        bare.headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        assert!(matches!(h.answer(at(T), &bare), Outcome::Answer(Resp { status: 403, .. })), "no custom header, no token");
        assert!(matches!(h.answer(at(T + 1), &tap(&t)), Outcome::Act(..)), "the tap's token survived");
    }

    /// Review A6: the page links to the kept record, and the record route lists more than the page's last 8.
    #[test]
    fn the_whole_record_is_readable() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        for i in 0..20 {
            h.problem(i, &format!("problem {i}"), "full text");
        }
        h.tick(at(30));
        let Outcome::Answer(r) = h.answer(at(30), &get("/winhelp/record", "localhost:8765")) else { panic!() };
        assert_eq!(r.status, 200);
        assert!(r.body.contains("problem 0") && r.body.contains("problem 19"), "{}", r.body);
        let Outcome::Answer(p) = h.answer(at(30), &get("/winhelp/", "localhost:8765")) else { panic!() };
        assert!(p.body.contains("href=\"/winhelp/record\""));
    }

    #[test]
    fn dashboard_paths_get_503_never_2xx() {
        let mut h = Helper::new(Fake::default(), Record::memory(), 8765);
        h.tick(at(0));
        for p in ["/", "/index.html", "/api/status", "/map.js", "/sw.js"] {
            let Outcome::Answer(r) = h.answer(at(0), &get(p, "localhost:8765")) else { panic!() };
            assert_eq!(r.status, 503, "{p}");
        }
    }

    /// Review 4, 6: the record says only what is known: a machine process appeared, and which program started wsl.exe just before.
    #[test]
    fn started_elsewhere_says_only_what_is_known() {
        let mut h = settled(Fake { starters: vec!["Code.exe".into()], ..Fake::default() });
        assert!(h.tick(at(T)));
        h.platform.up = true;
        assert!(!h.tick(at(T + 1)), "a machine came up without a request: give the port back");
        let e = h.record.last(1)[0].clone();
        assert_eq!(e.kind, Kind::StartedElsewhere);
        assert_eq!(e.text(), "A virtual machine came up after Code.exe started wsl.exe, not from this page");
        assert_eq!(h.platform.starts, 0);
        let mut h = settled(Fake::default());
        assert!(h.tick(at(T)));
        h.platform.up = true;
        h.tick(at(T + 1));
        assert_eq!(h.record.last(1)[0].text(), "A virtual machine process appeared, not from this page (no program is known to have started wsl.exe)");
    }

    /// Review 4: after a failed Start the page returns only on fresh proof: the settling time again, then two Down reads.
    #[test]
    fn failed_start_is_recorded_and_the_page_returns_on_fresh_proof() {
        let mut h = holding();
        h.act(at(T + 1), Action::StartLinux, "from this PC");
        assert!(!h.tick(at(T + 2)), "port free while Linux starts");
        assert!(!h.tick(at(T + 1 + START_WAIT)), "the start failed: no page yet");
        assert_eq!(h.record.last(1)[0].kind, Kind::StartFailed);
        let failed = T + 1 + START_WAIT;
        assert!(!h.tick(at(failed + SETTLE - 1)), "still settling");
        assert!(h.tick(at(failed + SETTLE)), "a minute later, with two fresh Down reads, the page again");
    }

    /// Server review 2: a Start that cannot even launch wsl.exe leaves Linux down, so the port is taken back at once (not after a
    /// settling minute); the 500 names the reason class itself.
    #[test]
    fn a_start_that_cannot_launch_takes_the_port_back_at_once() {
        let mut h = settled(Fake { start_fails: true, ..Fake::default() });
        assert!(h.tick(at(T)));
        let r = h.act(at(T), Action::StartLinux, "from this PC");
        assert_eq!(r.status, 500);
        assert!(r.body.contains("other error") && !r.body.contains("in the record"), "{}", r.body);
        assert!(h.tick(at(T + 1)), "Linux is still down: the page returns at the next read");
    }

    /// Server review 1: the OS's own error text (and the path it names) reaches no response: not the Start answer, not the page, not
    /// the record page, not the state.
    #[test]
    fn os_error_text_never_reaches_a_response() {
        const OS: &str = "Access is denied. (os error 5)";
        let mut h = settled(Fake { start_error: Some(format!("cannot start C:\\Windows\\System32\\wsl.exe: {OS}")), ..Fake::default() });
        assert!(h.tick(at(T)));
        let r = h.act(at(T), Action::StartLinux, "from this PC");
        assert_eq!(r.status, 500);
        assert!(r.body.contains("Windows refused the start"), "{}", r.body);
        let mut bodies = vec![r.body];
        for path in ["/winhelp/", "/winhelp/record", "/winhelp/state"] {
            let Outcome::Answer(p) = h.answer(at(T + 2), &get(path, "localhost:8765")) else { panic!() };
            bodies.push(p.body);
        }
        // a failed read of Linux's state, with the same OS text, is a problem note too
        h.platform.fail_read = true;
        h.tick(at(T + 3));
        for path in ["/winhelp/", "/winhelp/record"] {
            let Outcome::Answer(p) = h.answer(at(T + 4), &get(path, "localhost:8765")) else { panic!() };
            bodies.push(p.body);
        }
        for b in &bodies {
            for bad in ["Access is denied", "os error", "System32", "wsl.exe"] {
                assert!(!b.contains(bad), "{bad:?} reached a client: {b}");
            }
        }
        assert!(bodies[2].contains("Start Linux failed: Windows refused the start"), "the record keeps the class");
    }

    /// Server review 1: each reason class, from the text a Windows error gives.
    #[test]
    fn start_failures_fall_in_four_classes() {
        for (text, class) in [
            ("cannot start C:\\x\\wsl.exe: Access is denied. (os error 5)", "Windows refused the start"),
            ("cannot start wsl.exe: The system cannot find the file specified. (os error 2)", "wsl.exe not found"),
            ("cannot start wsl.exe: program not found", "wsl.exe not found"),
            ("cannot start wsl.exe: A connection attempt failed (os error 10060)", "timed out"),
            ("SystemRoot is not set", "other error"),
        ] {
            assert_eq!(reason_class(text), class, "{text}");
        }
    }

    /// Review 3: a read that fails counts as up: the port is let go even while it was held.
    #[test]
    fn unreadable_state_frees_the_port() {
        let mut h = holding();
        h.platform.fail_read = true;
        assert!(!h.tick(at(T + 1)));
        assert!(!h.tick(at(T + 2)));
        let problems = h.record.all().iter().filter(|e| e.kind == Kind::Problem).count();
        assert_eq!(problems, 1, "a lasting problem is recorded once");
    }
}
