//! The soft stop of `job serve` (SIGTERM): no new connection, requests in flight finish, at most `stop_grace` (config), and
//! a request still open then is, by what it is: a held question's ask or a `next` wait, safe to send again, answered 503
//! "restarting: ask again"; any other (a message send may already have delivered) closed without an answer, so that its
//! caller reports "unknown", never "refused".
//!
//! Every connection is registered here by the accept loop and leaves when its thread ends. Its [`Phase`] decides who may write
//! to it: the handler claims it before it writes, the stop claims it at the end of the grace.

use super::http::Out;
use serde_json::json;
use std::collections::HashMap;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What `Retry-After` says: a restart takes a few seconds.
const RETRY_AFTER_S: u32 = 3;
/// The longest the stop waits to hand one cut request its 503.
const CUT_WRITE: Duration = Duration::from_secs(1);

/// The one "restarting" reply: 503, `Retry-After`, and the held question's id when the request held one.
pub fn restarting_reply(question: Option<&str>) -> Out {
    let body = json!({"ok": false, "state": "restarting", "why": "restarting: ask again", "id": question});
    Out::json(503, &body).header("Retry-After", &RETRY_AFTER_S.to_string())
}

/// Where a connection stands.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    /// No byte of a request has arrived since the last answer.
    Idle,
    /// A request is being read or handled.
    Busy,
    /// Its handler is writing the answer.
    Writing,
    /// The stop answered it: the handler writes nothing.
    Cut,
}

pub struct Conn {
    sock: TcpStream,
    phase: Mutex<Phase>,
    /// May the request now on it be sent again without doing anything twice?
    repeatable: AtomicBool,
}

/// What a stop did.
#[derive(Debug, Clone, Copy)]
pub struct Report {
    pub finished: usize,
    pub restarting: usize,
    /// Closed without an answer: not safe to send again.
    pub unanswered: usize,
    /// Still being written when the grace ended.
    pub cut_mid_answer: usize,
    pub took: Duration,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stopped in {:.2} s: {} requests finished, {} answered \"restarting\"", self.took.as_secs_f64(), self.finished, self.restarting)?;
        if self.unanswered > 0 {
            write!(f, ", {} closed without an answer", self.unanswered)?;
        }
        if self.cut_mid_answer > 0 {
            write!(f, ", {} cut in the middle of their answer", self.cut_mid_answer)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Stop {
    stopping: AtomicBool,
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    left: Condvar,
    next: AtomicU64,
    /// Answers written since the stop began, `handed_back` ones among them.
    written: AtomicUsize,
    /// Held requests whose handler itself answered "restarting".
    handed_back: AtomicUsize,
}

/// A registered connection; it leaves the registry when dropped.
pub struct Registered {
    stop: Arc<Stop>,
    key: u64,
    conn: Arc<Conn>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.stop.conns.lock().expect("stop lock").remove(&self.key);
        self.stop.left.notify_all();
    }
}

impl Registered {
    /// The request now on this connection is safe to send again.
    pub fn repeatable(&self) {
        self.conn.repeatable.store(true, Ordering::SeqCst);
    }

    /// The first byte of a request has arrived.
    pub fn begin(&self) {
        let mut p = self.conn.phase.lock().expect("phase lock");
        if *p == Phase::Idle {
            *p = Phase::Busy;
            self.conn.repeatable.store(false, Ordering::SeqCst);
        }
    }

    /// May the handler write its answer? Not once the stop has answered.
    pub fn claim(&self) -> std::io::Result<()> {
        let mut p = self.conn.phase.lock().expect("phase lock");
        if *p == Phase::Cut {
            return Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "the stopping server already answered \"restarting\""));
        }
        *p = Phase::Writing;
        Ok(())
    }

    /// The answer is written.
    pub fn answered(&self) {
        *self.conn.phase.lock().expect("phase lock") = Phase::Idle;
        if self.stop.stopping() {
            self.stop.written.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Stop {
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// A held request is about to answer "restarting" itself.
    pub fn hand_back(&self) {
        self.handed_back.fetch_add(1, Ordering::SeqCst);
    }

    /// Adds a new connection; None once the server is stopping.
    pub fn register(self: &Arc<Self>, sock: &TcpStream) -> std::io::Result<Option<Registered>> {
        let conn = Arc::new(Conn { sock: sock.try_clone()?, phase: Mutex::new(Phase::Idle), repeatable: AtomicBool::new(false) });
        let mut conns = self.conns.lock().expect("stop lock");
        if self.stopping() {
            return Ok(None);
        }
        let key = self.next.fetch_add(1, Ordering::SeqCst);
        conns.insert(key, Arc::clone(&conn));
        Ok(Some(Registered { stop: Arc::clone(self), key, conn }))
    }

    /// Stops the server's connections: `listening` is woken so the accept loop ends, `wake` wakes the held requests, idle
    /// connections are closed, the rest have `grace` to finish; of what is left, the repeatable requests are answered
    /// "restarting" through `write` and the others are closed.
    pub fn drain(&self, grace: Duration, listening: SocketAddr, wake: impl FnOnce(), write: impl Fn(&mut TcpStream, Out) -> std::io::Result<()>) -> Report {
        let began = Instant::now();
        {
            let _conns = self.conns.lock().expect("stop lock"); // no connection registers once this is set
            self.stopping.store(true, Ordering::SeqCst);
        }
        let mut to = listening;
        if to.ip().is_unspecified() {
            to.set_ip(if to.is_ipv4() { std::net::Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
        }
        if let Err(e) = TcpStream::connect_timeout(&to, Duration::from_secs(1)) {
            eprintln!("job serve: stop: cannot wake the accept loop at {to}: {e}; new connections are refused when the process exits");
        }
        wake();
        let conns = self.conns.lock().expect("stop lock");
        for c in conns.values() {
            if *c.phase.lock().expect("phase lock") == Phase::Idle && nothing_queued(&c.sock) {
                if let Err(e) = c.sock.shutdown(Shutdown::Read) {
                    // a client that has just left
                    if e.kind() != std::io::ErrorKind::NotConnected {
                        eprintln!("job serve: stop: cannot close an idle connection: {e}");
                    }
                }
            }
        }
        let (conns, _) = self.left.wait_timeout_while(conns, grace.saturating_sub(began.elapsed()), |c| !c.is_empty()).expect("stop lock");
        let (mut cut, mut unanswered, mut mid) = (0, 0, 0);
        for c in conns.values() {
            let mut p = c.phase.lock().expect("phase lock");
            match *p {
                Phase::Busy => {
                    *p = Phase::Cut;
                    let again = c.repeatable.load(Ordering::SeqCst);
                    let ended = c.sock.try_clone().and_then(|mut s| {
                        if again {
                            s.set_nonblocking(false)?;
                            s.set_write_timeout(Some(CUT_WRITE))?;
                            write(&mut s, restarting_reply(None))?;
                        }
                        s.shutdown(Shutdown::Both)
                    });
                    *(if again { &mut cut } else { &mut unanswered }) += 1;
                    if let Err(e) = ended {
                        eprintln!("job serve: stop: a request could not be ended: {e}");
                    }
                }
                Phase::Writing => mid += 1,
                Phase::Idle | Phase::Cut => {}
            }
        }
        drop(conns);
        let back = self.handed_back.load(Ordering::SeqCst);
        Report { finished: self.written.load(Ordering::SeqCst).saturating_sub(back), restarting: back + cut, unanswered, cut_mid_answer: mid, took: began.elapsed() }
    }
}

/// Has the client sent nothing that is still unread? Does not wait and takes nothing.
fn nothing_queued(s: &TcpStream) -> bool {
    let mut b = 0u8;
    // SAFETY: the descriptor is open while `s` lives, and the buffer is one byte long
    let n = unsafe { libc::recv(s.as_raw_fd(), std::ptr::addr_of_mut!(b).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n <= 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Expected values: the review of the soft stop (only a repeatable request is answered; the rest are closed bare).
    #[test]
    fn at_the_bound_only_a_repeatable_request_is_answered() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(Stop::default());
        let open = |again: bool| {
            let client = TcpStream::connect(addr).unwrap();
            let registered = stop.register(&listener.accept().unwrap().0).unwrap().unwrap();
            registered.begin();
            if again {
                registered.repeatable();
            }
            (client, registered)
        };
        let ((mut wait, held_a), (mut send, held_b)) = (open(true), open(false));
        let report = stop.drain(Duration::from_millis(50), addr, || {}, |s, out| s.write_all(&out.body));
        assert_eq!((report.restarting, report.unanswered), (1, 1), "{report:?}");
        let read = |s: &mut TcpStream| {
            let mut t = String::new();
            s.read_to_string(&mut t).unwrap();
            t
        };
        assert!(read(&mut wait).contains("\"state\":\"restarting\""));
        assert_eq!(read(&mut send), "");
        drop((held_a, held_b));
    }
}
