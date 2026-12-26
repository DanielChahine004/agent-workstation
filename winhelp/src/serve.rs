//! The serving loop: holds the port only while `Helper::tick` says so, reads each connection on its own thread and answers it from the
//! loop, so all state stays on one thread.

use crate::helper::{Helper, Outcome};
use crate::http::{self, Req, Resp};
use crate::{now, Platform};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const TICK: Duration = Duration::from_millis(500);
const NAP: Duration = Duration::from_millis(30);
/// Connections read at once. At the cap, the oldest that has sent nothing is closed to make room (review 2, R8), so idle sockets
/// cannot keep a Start request out; when all have sent something, the new one is closed.
pub const MAX_CONN: usize = 16;

/// A connection being read: a handle to close it, whether it has sent a byte, whether its thread is done.
struct Conn {
    at: Instant,
    sock: TcpStream,
    sent: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

/// Marks its connection done when the thread ends.
struct Slot(Arc<AtomicBool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Makes room for one more connection: true when there is room.
fn make_room(conns: &mut Vec<Conn>) -> bool {
    conns.retain(|c| !c.done.load(Ordering::SeqCst));
    if conns.len() < MAX_CONN {
        return true;
    }
    let idle = conns.iter().enumerate().filter(|(_, c)| !c.sent.load(Ordering::SeqCst)).min_by_key(|(_, c)| c.at).map(|(i, _)| i);
    match idle {
        Some(i) => {
            let c = conns.remove(i);
            // fallback: a socket that is already closed needs no closing; its thread ends on its own
            let _ = c.sock.shutdown(std::net::Shutdown::Both);
            true
        }
        None => false,
    }
}

/// A request read by a connection thread, with the way back to it.
struct Job {
    req: Req,
    back: Sender<Resp>,
}

fn handle(mut s: TcpStream, to_loop: Sender<Job>, sent: Arc<AtomicBool>, _slot: Slot) {
    if let Err(e) = s.set_write_timeout(Some(http::DEADLINE)) {
        eprintln!("workstation-helper: a connection refused its write timeout: {e}");
        return;
    }
    let resp = match http::read_marking(&s, http::DEADLINE, &sent) {
        Ok(req) => {
            let (back, answer) = channel();
            // fallback: the serving loop has ended, so nobody is left to answer this request
            if to_loop.send(Job { req, back }).is_err() {
                return;
            }
            match answer.recv_timeout(Duration::from_secs(10)) {
                Ok(r) => r,
                Err(e) => Resp::text(500, format!("workstation-helper: no answer from the serving loop: {e}")),
            }
        }
        Err(e) => Resp::text(400, format!("workstation-helper: {e}")),
    };
    if let Err(e) = http::write(&mut s, &resp) {
        eprintln!("workstation-helper: writing an answer: {e}");
    }
    // the loop holds a clone of this socket (to close it at the cap), so dropping this one would not end the connection
    // fallback: a socket the client has closed already needs no closing
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// Runs until `stop` returns true (tests) or forever. `bind` is the address to listen on while Linux is down.
pub fn run<P: Platform>(h: &mut Helper<P>, bind: &str, stop: &dyn Fn() -> bool) {
    let (to_loop, jobs): (Sender<Job>, Receiver<Job>) = channel();
    let mut listener: Option<TcpListener> = None;
    let mut conns: Vec<Conn> = Vec::new();
    let mut next_tick = Instant::now();
    while !stop() {
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            let hold = h.tick(now());
            match (hold, listener.is_some()) {
                (true, false) => match TcpListener::bind(bind).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                    Ok(l) => {
                        h.clear_problem();
                        listener = Some(l);
                    }
                    Err(e) => h.problem(now(), format!("Linux is stopped but port {} is held by another program ({e}); the page cannot be shown", h.port)),
                },
                (false, true) => listener = None,
                _ => {}
            }
        }
        if let Some(l) = &listener {
            loop {
                match l.accept() {
                    Ok((s, _)) => {
                        // the accepted socket must block (it may inherit the listener's non-blocking mode)
                        if let Err(e) = s.set_nonblocking(false) {
                            eprintln!("workstation-helper: a connection could not be set to blocking: {e}");
                            continue;
                        }
                        if !make_room(&mut conns) {
                            drop(s); // every connection at the cap is sending a request: this one is closed unread
                            continue;
                        }
                        let sock = match s.try_clone() {
                            Ok(c) => c,
                            Err(e) => {
                                eprintln!("workstation-helper: a connection could not be kept track of: {e}");
                                continue;
                            }
                        };
                        let (sent, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
                        conns.push(Conn { at: Instant::now(), sock, sent: sent.clone(), done: done.clone() });
                        let tx = to_loop.clone();
                        std::thread::spawn(move || handle(s, tx, sent, Slot(done)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("workstation-helper: accept: {e}");
                        break;
                    }
                }
            }
        }
        // fallback: an empty queue ends this pass; the loop never drops its own sender, so it cannot disconnect
        while let Ok(job) = jobs.try_recv() {
            let resp = match h.answer(now(), &job.req) {
                Outcome::Answer(r) => r,
                Outcome::Act(a, via) => {
                    // the port goes first, so WSL's forwarding can take it as Linux comes up; the answer travels on the open connection
                    listener = None;
                    let r = h.act(now(), a, via);
                    next_tick = Instant::now() + TICK;
                    r
                }
            };
            // fallback: the connection timed out and went away; its client already saw an error
            if job.back.send(resp).is_err() {
                eprintln!("workstation-helper: a connection closed before its answer");
            }
        }
        std::thread::sleep(NAP);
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

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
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

    #[test]
    fn whole_flow_over_tcp() {
        let port = free_port();
        let h = Arc::new(Mutex::new(Some(Helper::new(Fake { start_works: true, ..Fake::default() }, Record::memory(), port))));
        let stop = Arc::new(AtomicBool::new(false));
        let (h2, stop2) = (h.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            let mut helper = h2.lock().unwrap().take().unwrap();
            crate::serve::run(&mut helper, &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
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

    /// Review A5 and review 2, R8: idle connections up to and past the cap cannot keep a real request out.
    #[test]
    fn idle_connections_cannot_keep_a_request_out() {
        let port = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut helper = Helper::new(Fake::default(), Record::memory(), port);
            crate::serve::run(&mut helper, &format!("127.0.0.1:{port}"), &|| stop2.load(Ordering::SeqCst));
        });
        assert!(wait_for(|| TcpStream::connect(("127.0.0.1", port)).is_ok()));
        let idle: Vec<TcpStream> = (0..crate::serve::MAX_CONN + 8).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        // no wait needed: connections are accepted in the order they were made, so the idle ones are all in before each request
        let host = format!("127.0.0.1:{port}");
        let mut served = 0;
        for _ in 0..5 {
            if send(port, &format!("GET /winhelp/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).map(|r| r.starts_with("HTTP/1.1 200")).unwrap_or(false) {
                served += 1;
            }
        }
        assert_eq!(served, 5, "every real request is served while {} idle connections stay open", idle.len());
        drop(idle);
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
    }

}
