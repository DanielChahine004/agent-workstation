//! The serving loop: holds the port only while `Helper::tick` says so, reads each connection on its own thread and answers it from the
//! loop, so all state stays on one thread. When the port goes, every open connection goes with it (review 4, 3).

use crate::helper::{Helper, Outcome};
use crate::http::{self, Req, Resp};
use crate::Platform;
use std::collections::HashMap;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const TICK: Duration = Duration::from_millis(500);
const NAP: Duration = Duration::from_millis(30);
/// Connections read at once; one past this is closed at once, so a flood cannot grow threads or memory (review A5). A program on
/// this PC that keeps 16 open can so keep the page from answering; that is not defended (review 3: it could end the helper too).
pub const MAX_CONN: usize = 16;
/// Connections past `MAX_CONN` that are answered 503 at once; one more is closed with no answer.
pub const MAX_REFUSING: usize = 16;
/// Connections taken in one pass of the loop, so a flood of connects cannot keep the tick, a release or a job waiting.
pub const MAX_ACCEPTS: usize = 32;

/// The open connections, by number: a second handle to each, so the loop can close them all when it lets the port go.
type Conns = Arc<Mutex<HashMap<u64, TcpStream>>>;

fn lock(c: &Conns) -> MutexGuard<'_, HashMap<u64, TcpStream>> {
    // fallback: a poisoned lock still holds the right map; only the connection thread that panicked is gone
    c.lock().unwrap_or_else(|p| p.into_inner())
}

/// Holds a connection's place while its thread lives.
struct Slot {
    id: u64,
    conns: Conns,
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.conns).remove(&self.id);
    }
}

/// A request read by a connection thread, with the way back to it and its connection's number.
struct Job {
    req: Req,
    back: Sender<Resp>,
    conn: u64,
}

/// Readies an accepted socket: blocking (it may inherit the listener's non-blocking mode) and, on Windows, not inherited by any
/// program the helper starts (review 4, 3).
pub fn prepare(s: &TcpStream) -> Result<(), String> {
    s.set_nonblocking(false).map_err(|e| format!("a connection could not be set to blocking: {e}"))?;
    #[cfg(windows)]
    crate::win::no_inherit(s)?;
    Ok(())
}

/// Closes every open connection (read ones and refused ones) but `keep`: after the port goes no request reaches the helper on a
/// connection opened before, and none lingers.
fn close_all(conns: &Conns, refused: &Conns, keep: Option<u64>) {
    for map in [conns, refused] {
        for (id, s) in lock(map).iter() {
            if Some(*id) != keep {
                if let Err(e) = s.shutdown(Shutdown::Both) {
                    eprintln!("workstation-helper: closing a connection: {e}");
                }
            }
        }
    }
}

/// How long a connection waits for the loop's answer: the Start route runs `wsl.exe`, which can take longer than a page.
pub fn loop_wait(req: &Req) -> Duration {
    if req.method == "POST" && req.route() == "/winhelp/start" {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(10)
    }
}

fn handle(mut s: TcpStream, to_loop: Sender<Job>, slot: Slot) {
    if let Err(e) = s.set_write_timeout(Some(http::DEADLINE)) {
        eprintln!("workstation-helper: a connection refused its write timeout: {e}");
        return;
    }
    let resp = match http::read(&s, http::DEADLINE) {
        Ok(req) => {
            let wait_for = req.clone();
            let (back, answer) = channel();
            // fallback: the serving loop has ended, so nobody is left to answer this request
            if to_loop.send(Job { req, back, conn: slot.id }).is_err() {
                return;
            }
            match answer.recv_timeout(loop_wait(&wait_for)) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("workstation-helper: no answer from the serving loop: {e}");
                    Resp::text(500, "workstation-helper: the helper is busy; try again")
                }
            }
        }
        // nothing came on the connection (a browser's idle preconnect): closed with no answer
        Err(http::ReadErr::Idle) => return,
        // part of a request came: a short plain page with a way back; the reason stays in the helper's own log
        Err(http::ReadErr::Bad(why)) => {
            eprintln!("workstation-helper: a request was refused: {why}");
            Resp::new(400, "text/html; charset=utf-8", http::BAD_PAGE)
        }
    };
    if let Err(e) = http::write(&mut s, &resp) {
        eprintln!("workstation-helper: writing an answer: {e}");
        return;
    }
    if let Err(e) = http::finish(&mut s) {
        eprintln!("workstation-helper: ending a connection: {e}");
    }
}

/// Past the cap: a short 503, then the same orderly end as any answer, on a thread of its own so the accept loop never waits. At most
/// `MAX_REFUSING` of these run; a flood past that is closed at once, unanswered.
fn refuse(mut s: TcpStream, id: u64, refusing: &Arc<AtomicUsize>, refused: &Conns) {
    if refusing.fetch_add(1, Ordering::SeqCst) >= MAX_REFUSING {
        refusing.fetch_sub(1, Ordering::SeqCst);
        return; // the flood past the refusal cap: closed unanswered
    }
    let second = match s.try_clone() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("workstation-helper: a refused connection could not be tracked, so it is closed: {e}");
            refusing.fetch_sub(1, Ordering::SeqCst);
            return;
        }
    };
    // tracked apart from the connections read, and not counted towards MAX_CONN, so the release closes it too
    lock(refused).insert(id, second);
    let slot = Slot { id, conns: refused.clone() };
    let refusing = refusing.clone();
    std::thread::spawn(move || {
        let r = Resp::text(503, "workstation-helper: too many connections; try again");
        let sent = s.set_write_timeout(Some(http::DEADLINE)).and_then(|()| http::write(&mut s, &r)).and_then(|()| http::finish(&mut s));
        if let Err(e) = sent {
            eprintln!("workstation-helper: refusing a connection: {e}");
        }
        drop(slot); // untracked: its connection is closing
        refusing.fetch_sub(1, Ordering::SeqCst);
    });
}

/// What one pass of accepting needs.
struct Accepting<'a> {
    conns: &'a Conns,
    refused: &'a Conns,
    refusing: &'a Arc<AtomicUsize>,
    to_loop: &'a Sender<Job>,
    next_id: &'a mut u64,
}

/// Takes in the connections waiting on `l`, at most `MAX_ACCEPTS`, so a flood of connects cannot keep the tick, a release or a job
/// waiting; the rest wait for the next pass. Returns how many it took (accepted, refused or failed).
fn accept_pass(l: &TcpListener, a: &mut Accepting) -> usize {
    let mut taken = 0;
    while taken < MAX_ACCEPTS {
        match l.accept() {
            Ok((s, _)) => {
                taken += 1;
                if let Err(e) = prepare(&s) {
                    eprintln!("workstation-helper: {e}");
                    continue;
                }
                *a.next_id += 1;
                let id = *a.next_id;
                let mut open = lock(a.conns);
                if open.len() >= MAX_CONN {
                    drop(open);
                    refuse(s, id, a.refusing, a.refused); // over the cap: a 503, then closed
                    continue;
                }
                let second = match s.try_clone() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("workstation-helper: a connection could not be tracked, so it is closed: {e}");
                        continue;
                    }
                };
                open.insert(id, second);
                drop(open);
                let (tx, slot) = (a.to_loop.clone(), Slot { id, conns: a.conns.clone() });
                std::thread::spawn(move || handle(s, tx, slot));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => {
                eprintln!("workstation-helper: accept: {e}");
                break;
            }
        }
    }
    taken
}

/// Binds the port, non-blocking and (on Windows) not inherited.
fn listen(bind: &str) -> Result<TcpListener, String> {
    ready(TcpListener::bind(bind).map_err(|e| e.to_string())?)
}

/// Makes a bound listener non-blocking and (on Windows) not inherited.
fn ready(l: TcpListener) -> Result<TcpListener, String> {
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    crate::win::no_inherit(&l)?;
    Ok(l)
}

/// Runs until `stop` returns true (tests) or forever. `bind` is the address to listen on while Linux is down.
pub fn run<P: Platform>(h: &mut Helper<P>, bind: &str, stop: &dyn Fn() -> bool) {
    run_on(h, None, bind, stop)
}

/// `run`, with a listener that is already bound (tests: a port found free and bound later can be taken in between). The loop takes
/// it the first time the helper holds the port; later holds bind `bind` again.
pub fn run_on<P: Platform>(h: &mut Helper<P>, mut first: Option<TcpListener>, bind: &str, stop: &dyn Fn() -> bool) {
    let (to_loop, jobs): (Sender<Job>, Receiver<Job>) = channel();
    let mut listener: Option<TcpListener> = None;
    let conns: Conns = Arc::new(Mutex::new(HashMap::new()));
    let mut next_id: u64 = 0;
    let refusing = Arc::new(AtomicUsize::new(0));
    let refused: Conns = Arc::new(Mutex::new(HashMap::new()));
    let mut pending: Option<Job> = None;
    let mut next_tick = Instant::now();
    while !stop() {
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            let n = h.now();
            let hold = h.tick(n);
            match (hold, listener.is_some()) {
                (true, false) => match match first.take() {
                    Some(l) => ready(l),
                    None => listen(bind),
                } {
                    Ok(l) => {
                        h.clear_problem();
                        listener = Some(l);
                    }
                    Err(e) => {
                        let what = format!("Linux is stopped but port {} is held by another program; the page cannot be shown", h.port);
                        h.problem(crate::now(), &what, &e)
                    }
                },
                (false, true) => {
                    listener = None;
                    close_all(&conns, &refused, None);
                }
                _ => {}
            }
        }
        if let Some(l) = &listener {
            accept_pass(l, &mut Accepting { conns: &conns, refused: &refused, refusing: &refusing, to_loop: &to_loop, next_id: &mut next_id });
        }
        // fallback: an empty queue ends this pass; the loop never drops its own sender, so it cannot disconnect
        loop {
            let job = match pending.take() {
                Some(j) => j,
                None => match jobs.try_recv() {
                    Ok(j) => j,
                    // fallback: an empty queue ends this pass; the loop never drops its own sender, so it cannot disconnect
                    Err(_) => break,
                },
            };
            let n = h.now();
            let resp = match h.answer(n, &job.req) {
                Outcome::Answer(r) => r,
                Outcome::Act(a, via) => {
                    // the port and every other connection go first, so WSL's forwarding can take the port as Linux comes up; the
                    // answer travels on this request's own connection
                    listener = None;
                    close_all(&conns, &refused, Some(job.conn));
                    let r = h.act(n, a, via);
                    next_tick = Instant::now() + TICK;
                    r
                }
            };
            // fallback: the connection timed out or was closed with the port; its client already saw an error
            if job.back.send(resp).is_err() {
                eprintln!("workstation-helper: a connection closed before its answer");
            }
        }
        // fallback: no job within the nap is the normal case; a job that arrives wakes the loop at once
        if let Ok(j) = jobs.recv_timeout(NAP) {
            pending = Some(j);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::helper::tests::Fake;
    use crate::helper::Helper;
    use crate::record::{Kind, Record};
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A listener bound now and kept: no other test can take its port before the server uses it.
    fn bound() -> (std::net::TcpListener, u16) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        (l, p)
    }

    fn send(port: u16, raw: &str) -> Result<String, std::io::Error> {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.write_all(raw.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    /// Waits for a condition, up to 10 s (no fixed sleep followed by a timing assertion).
    fn wait_for(mut f: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Whether the helper closed this connection within 3 s (a read gives 0 bytes or a reset, not a timeout).
    fn closed_soon(s: &mut TcpStream) -> Result<(), String> {
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut b = [0u8; 16];
        match s.read(&mut b) {
            Ok(0) => Ok(()),
            Ok(n) => Err(format!("{n} bytes came: {:?}", String::from_utf8_lossy(&b[..n]))),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Err(format!("still open after 3 s: {e}")),
            Err(_) => Ok(()),
        }
    }

    #[test]
    fn whole_flow_over_tcp() {
        let (l, port) = bound();
        let h = Arc::new(Mutex::new(Some(Helper::new(Fake { start_works: true, ..Fake::default() }, Record::memory(), port))));
        let stop = Arc::new(AtomicBool::new(false));
        let (h2, stop2) = (h.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            let mut helper = h2.lock().unwrap().take().unwrap();
            helper.settle = 0; // the real clock: no minute's wait
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
            *h2.lock().unwrap() = Some(helper);
        });
        let host = format!("127.0.0.1:{port}");
        let mut page = String::new();
        assert!(wait_for(|| match send(port, &format!("GET /winhelp/ HTTP/1.1\r\nHost: {host}\r\n\r\n")) {
            Ok(r) => {
                page = r;
                true
            }
            Err(_) => false,
        }));
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("X-Workstation-Helper: stopped"));
        let tr = send(port, &format!("GET /winhelp/token HTTP/1.1\r\nHost: {host}\r\nX-Requested-By: workstation-helper\r\n\r\n")).unwrap();
        assert!(tr.starts_with("HTTP/1.1 200"), "{tr}");
        let i = tr.find("{\"token\":\"").unwrap() + 10;
        let token = &tr[i..i + 32];
        let body = format!("token={token}");
        let tap = format!(
            "POST /winhelp/start HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nX-Requested-By: workstation-helper\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let r = send(port, &tap).unwrap();
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(wait_for(|| send(port, "GET / HTTP/1.1\r\n\r\n").is_err()), "after the tap the port is free");
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        let helper = h.lock().unwrap().take().unwrap();
        assert_eq!(helper.platform.starts, 1);
        let kinds: Vec<Kind> = helper.record.last(10).iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&Kind::StartRequested), "{kinds:?}"); // Linux coming up after the tap: helper::tests
    }

    /// The Start answer is followed at once by a free port: the helper holds the dashboard's port only while Linux is down, and
    /// WSL's forwarding needs it free as Linux comes up (reviews 3 and 4).
    #[test]
    fn the_port_is_free_right_after_the_start_answer() {
        let (l, port) = bound();
        let h = Arc::new(Mutex::new(Some(Helper::new(Fake { start_works: true, ..Fake::default() }, Record::memory(), port))));
        let stop = Arc::new(AtomicBool::new(false));
        let (h2, stop2) = (h.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            let mut helper = h2.lock().unwrap().take().unwrap();
            helper.settle = 0;
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
        });
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/ HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let tr = send(port, &format!("GET /winhelp/token HTTP/1.1\r\nHost: {host}\r\nX-Requested-By: workstation-helper\r\n\r\n")).unwrap();
        let i = tr.find("{\"token\":\"").unwrap() + 10;
        let body = format!("token={}", &tr[i..i + 32]);
        let tap = format!(
            "POST /winhelp/start HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nX-Requested-By: workstation-helper\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let r = send(port, &tap).unwrap();
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        // server review 6: what WSL's forwarding does: bind the port, within 300 ms of the answer; a connection that fails for any
        // reason but "refused" (a reset, a timeout) means something still holds it
        let end = Instant::now() + Duration::from_millis(300);
        let mut bound_at = None;
        let mut last = String::from("no try");
        while Instant::now() < end {
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => {
                    bound_at = Some(l);
                    break;
                }
                Err(e) => last = e.to_string(),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let probe = bound_at.is_some();
        drop(bound_at);
        let refused = match TcpStream::connect(("127.0.0.1", port)) {
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionRefused,
            Ok(_) => false,
        };
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert!(probe, "the port could not be bound within 300 ms of the Start answer: {last}");
        assert!(refused, "after the port was freed a connection was not refused");
    }

    /// Server review 2: a Start that fails (wsl.exe cannot be started) leaves Linux down, so the port is held again within 1 s of the
    /// failed answer, and the 500 names the reason class, not the OS text.
    #[test]
    fn a_failed_start_takes_the_port_back_within_a_second() {
        let (l, port) = bound();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut helper = Helper::new(Fake { start_error: Some("cannot start wsl.exe: Access is denied. (os error 5)".into()), ..Fake::default() }, Record::memory(), port);
            helper.settle = 0;
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
        });
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/ HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let tr = send(port, &format!("GET /winhelp/token HTTP/1.1\r\nHost: {host}\r\nX-Requested-By: workstation-helper\r\n\r\n")).unwrap();
        let i = tr.find("{\"token\":\"").unwrap() + 10;
        let body = format!("token={}", &tr[i..i + 32]);
        let tap = format!("POST /winhelp/start HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nX-Requested-By: workstation-helper\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let r = send(port, &tap).unwrap();
        let answered = Instant::now();
        assert!(r.starts_with("HTTP/1.1 500"), "{r}");
        assert!(r.contains("Windows refused the start") && !r.contains("Access is denied") && !r.contains("os error"), "{r}");
        let mut held = false;
        while answered.elapsed() < Duration::from_secs(1) {
            if send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false) {
                held = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert!(held, "the port was not held again within 1 s of the failed Start");
    }

    /// Server review 4: the Start route waits 30 s for the loop (a `wsl.exe` start can take long), other routes 10 s.
    #[test]
    fn the_start_route_waits_longer_for_the_loop() {
        let r = |m: &str, p: &str| crate::http::Req { method: m.into(), path: p.into(), ..Default::default() };
        assert_eq!(crate::serve::loop_wait(&r("POST", "/winhelp/start")), Duration::from_secs(30));
        assert_eq!(crate::serve::loop_wait(&r("GET", "/winhelp/state")), Duration::from_secs(10));
        assert_eq!(crate::serve::loop_wait(&r("GET", "/winhelp/start")), Duration::from_secs(10));
    }

    /// Review 4, 3: when Linux comes up and the port goes, a connection opened before goes too: no answer "Linux is stopped" after
    /// the release, and no Start acted on.
    #[test]
    fn connections_are_closed_with_the_port() {
        let (l, port) = bound();
        let up = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (up2, stop2) = (up.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            let mut helper = Helper::new(Fake { shared_up: Some(up2), ..Fake::default() }, Record::memory(), port);
            helper.settle = 0;
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
            helper
        });
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let mut idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
        std::thread::sleep(Duration::from_millis(100)); // accepted and tracked
        up.store(true, Ordering::SeqCst);
        let r = closed_soon(&mut idle);
        stop.store(true, Ordering::SeqCst);
        let helper = t.join().unwrap();
        assert_eq!(r, Ok(()), "the idle connection outlived the release");
        assert_eq!(helper.platform.starts, 0);
    }

    /// Review A5: idle connections past the cap are closed at once, and the page still answers once they go.
    #[test]
    fn connections_past_the_cap_are_closed() {
        let (l, port) = bound();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut helper = Helper::new(Fake::default(), Record::memory(), port);
            helper.settle = 0; // the real clock: no minute's wait
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
        });
        // server review 7: connects made before the helper serves wait in the backlog and are taken in any mix with the probe; wait
        // until the helper itself answers, then fill the cap, well inside the 5 s idle limit that would free the places
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let idle: Vec<TcpStream> = (0..crate::serve::MAX_CONN).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        std::thread::sleep(Duration::from_millis(300)); // all 16 accepted and tracked
        // an extra connection is answered 503 and closed by the helper
        let mut extra = TcpStream::connect(("127.0.0.1", port)).unwrap();
        extra.set_read_timeout(Some(Duration::from_secs(10))).unwrap(); // a bound for a starved loop, not a retry
        let mut answer = String::new();
        extra.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503"), "an extra connection gets a 503 at once: {answer:?}");
        drop(idle);
        assert!(wait_for(|| send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
    }

    /// Round 3, 1: a connection that sends nothing (a browser's idle preconnect) is closed at the idle limit with no answer: 0 bytes.
    #[test]
    fn an_idle_connection_is_closed_with_no_answer() {
        let sv = Served::start();
        let mut s = TcpStream::connect(("127.0.0.1", sv.port)).unwrap();
        s.set_read_timeout(Some(crate::http::DEADLINE + Duration::from_secs(5))).unwrap(); // a bound past the idle limit, not a retry
        let mut got = Vec::new();
        let r = s.read_to_end(&mut got);
        assert!(got.is_empty(), "an idle connection got {:?}", String::from_utf8_lossy(&got));
        assert!(r.is_ok() || r.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset), "closed by the helper, not left open");
    }

    /// Round 3, 1: a partial head that times out gets a short plain 400 page with a way back and no internal or OS error text.
    #[test]
    fn a_partial_request_gets_a_plain_400_without_error_text() {
        let sv = Served::start();
        let mut s = TcpStream::connect(("127.0.0.1", sv.port)).unwrap();
        s.set_read_timeout(Some(crate::http::DEADLINE + Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /winhelp/ HTT").unwrap(); // no line end: the head never completes
        let mut got = String::new();
        s.read_to_string(&mut got).unwrap();
        assert!(got.starts_with("HTTP/1.1 400"), "{got:?}");
        assert!(got.contains("Back to the start page") && got.contains(r#"href="/""#) && !got.contains(r#"href="/winhelp/""#), "{got:?}");
        for bad in ["os error", "workstation-helper:", "reading the request", "timed out", "deadline", "10060"] {
            assert!(!got.contains(bad), "{bad:?} reached the client: {got:?}");
        }
    }

    /// A helper on a bound listener, serving until the guard drops.
    struct Served {
        port: u16,
        stop: Arc<AtomicBool>,
        t: Option<std::thread::JoinHandle<()>>,
    }

    impl Served {
        fn start() -> Served {
            let (l, port) = bound();
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();
            let t = std::thread::spawn(move || {
                let mut helper = Helper::new(Fake::default(), Record::memory(), port);
                helper.settle = 0;
                crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
            });
            Served { port, stop, t: Some(t) }
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.t.take() {
                let _ = t.join();
            }
        }
    }

    /// Sends all of `raw` before reading anything, then reads the answer to its end (the client a browser is: it does not read
    /// while it writes).
    fn send_then_read(port: u16, raw: &[u8]) -> Result<String, std::io::Error> {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(8)))?;
        s.write_all(raw)?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    /// An answer is not turned into a reset by request bytes the server never read: 40 KB follow a complete request, 20 KB past what
    /// the head reader takes in.
    #[test]
    fn an_answer_survives_unread_request_bytes() {
        let sv = Served::start();
        let mut raw = format!("GET /winhelp/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", sv.port).into_bytes();
        raw.extend(std::iter::repeat_n(b'x', 40 * 1024));
        let r = send_then_read(sv.port, &raw).unwrap();
        assert!(r.starts_with("HTTP/1.1 200"), "{r:?}");
    }

    /// A request refused for its body (over 4096 bytes) still gets its 400, with the body on its way.
    #[test]
    fn a_refused_body_still_gets_its_400() {
        let sv = Served::start();
        let mut raw = format!("POST /winhelp/start HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 40000\r\n\r\n", sv.port).into_bytes();
        raw.extend(std::iter::repeat_n(b'x', 40_000));
        let r = send_then_read(sv.port, &raw).unwrap();
        assert!(r.starts_with("HTTP/1.1 400"), "{r:?}");
    }

    /// A helper whose Linux the test brings up (`up`): it holds the port until then, and lets it go after.
    fn start_until_up(up: Arc<AtomicBool>) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>, u16) {
        let (l, port) = bound();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut helper = Helper::new(Fake { shared_up: Some(up), ..Fake::default() }, Record::memory(), port);
            helper.settle = 0;
            crate::serve::run_on(&mut helper, Some(l), &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
        });
        (stop, t, port)
    }

    /// A connection refused past the cap goes with the port like any other: 4 refused clients keep their sockets open, the port is
    /// released, and each is closed well before the 2 s a refused connection may linger (a write to a closed peer fails).
    #[test]
    fn refused_connections_close_with_the_port() {
        let up = Arc::new(AtomicBool::new(false));
        let (stop, t, port) = start_until_up(up.clone());
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let _idle: Vec<TcpStream> = (0..crate::serve::MAX_CONN).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        std::thread::sleep(Duration::from_millis(200)); // accepted and tracked
        let mut refused: Vec<TcpStream> = (0..4).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        for s in &mut refused {
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut answer = String::new();
            s.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 503"), "{answer:?}");
        }
        up.store(true, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_millis(1500);
        let mut open = refused.len();
        for s in &mut refused {
            while Instant::now() < end {
                if s.write_all(b"x").is_err() {
                    open -= 1;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert_eq!(open, 0, "refused connections still open 1.5 s after the port went");
    }

    /// A flood of connects does not keep the loop from its tick: with 4 threads connecting without pause, the release still closes an
    /// idle connection within 3 s.
    #[test]
    fn a_connect_flood_does_not_stop_the_release() {
        let up = Arc::new(AtomicBool::new(false));
        let (stop, t, port) = start_until_up(up.clone());
        let host = format!("127.0.0.1:{port}");
        assert!(wait_for(|| send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false)));
        let mut idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
        std::thread::sleep(Duration::from_millis(200)); // accepted and tracked
        let flood_stop = Arc::new(AtomicBool::new(false));
        let flooders: Vec<_> = (0..4)
            .map(|_| {
                let fs = flood_stop.clone();
                std::thread::spawn(move || {
                    while !fs.load(Ordering::SeqCst) {
                        drop(TcpStream::connect(("127.0.0.1", port)));
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300)); // the flood is under way
        up.store(true, Ordering::SeqCst);
        let r = closed_soon(&mut idle);
        flood_stop.store(true, Ordering::SeqCst);
        for f in flooders {
            f.join().unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert_eq!(r, Ok(()), "the release did not run under a connect flood");
    }

    /// One pass takes in at most `MAX_ACCEPTS` of the connections waiting; the rest wait for the next pass.
    #[test]
    fn one_accept_pass_is_bounded() {
        let (l, port) = bound();
        l.set_nonblocking(true).unwrap();
        let waiting: Vec<TcpStream> = (0..3 * crate::serve::MAX_ACCEPTS).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        let conns = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let refused = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let refusing = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (to_loop, _jobs) = std::sync::mpsc::channel();
        let mut next_id = 0u64;
        let mut a = super::Accepting { conns: &conns, refused: &refused, refusing: &refusing, to_loop: &to_loop, next_id: &mut next_id };
        assert_eq!(super::accept_pass(&l, &mut a), crate::serve::MAX_ACCEPTS, "the first pass takes its limit and leaves the rest");
        assert!(super::accept_pass(&l, &mut a) > 0, "the rest wait for the next pass");
        drop(waiting);
    }

    /// Review 4, 3: an accepted socket is not inherited by a program the helper starts (its wsl.exe).
    #[cfg(windows)]
    #[test]
    fn accepted_sockets_are_not_inherited() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        eprintln!("inheritable as accepted, before prepare: {:?}", crate::win::inherits(&s));
        super::prepare(&s).unwrap();
        assert_eq!(crate::win::inherits(&s), Ok(false));
        let l2 = super::listen("127.0.0.1:0").unwrap();
        assert_eq!(crate::win::inherits(&l2), Ok(false), "nor the listener");
    }
}
