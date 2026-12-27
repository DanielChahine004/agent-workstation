//! A stand-in push service and a browser's keys, shared by `tests/push.rs` and `tests/vpn.rs`.
use job::push::crypto;
use ring::agreement::{self, EphemeralPrivateKey};
use ring::rand::SystemRandom;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Hit {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A push service: answers 201 to every POST and keeps what it was sent.
pub struct StandIn {
    pub port: u16,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl StandIn {
    pub fn start() -> StandIn {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
        let h2 = Arc::clone(&hits);
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                let mut headers = vec![];
                loop {
                    let mut l = String::new();
                    r.read_line(&mut l).unwrap();
                    let l = l.trim_end().to_string();
                    if l.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(": ") {
                        headers.push((k.to_string(), v.to_string()));
                    }
                }
                let n: usize = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                let mut body = vec![0u8; n];
                r.read_exact(&mut body).unwrap();
                h2.lock().unwrap().push(Hit { path, headers, body });
                let mut c = c;
                c.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        StandIn { port, hits }
    }

    pub fn url(&self, p: &str) -> String {
        format!("http://127.0.0.1:{}{p}", self.port)
    }

    pub fn count(&self, path: &str) -> usize {
        self.hits.lock().unwrap().iter().filter(|h| h.path == path).count()
    }

    pub fn take(&self, path: &str, secs: u64) -> Hit {
        let t0 = Instant::now();
        loop {
            {
                let mut g = self.hits.lock().unwrap();
                if let Some(i) = g.iter().position(|h| h.path == path) {
                    return g.remove(i);
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(secs), "nothing arrived at the stand-in endpoint {path} in {secs} s");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// A browser's keys: the private key stays here, so the stand-in can read what it is sent.
pub struct Device {
    key: Option<EphemeralPrivateKey>,
    public: Vec<u8>,
    auth: [u8; 16],
}

impl Device {
    pub fn new() -> Device {
        let key = EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new()).unwrap();
        let public = key.compute_public_key().unwrap().as_ref().to_vec();
        let mut auth = [0u8; 16];
        job::core::random::fill(&mut auth).unwrap();
        Device { key: Some(key), public, auth }
    }

    pub fn sub(&self, endpoint: &str) -> Value {
        json!({"endpoint": endpoint, "keys": {"p256dh": crypto::b64u(&self.public), "auth": crypto::b64u(&self.auth)}})
    }

    pub fn read(&mut self, h: &Hit) -> Value {
        let plain = crypto::decrypt(&h.body, self.key.take().expect("a key reads one message"), &self.public, &self.auth).expect("the body decrypts with this device's keys");
        serde_json::from_slice(&plain).unwrap()
    }
}
