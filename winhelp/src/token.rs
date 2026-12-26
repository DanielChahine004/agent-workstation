//! One-use tokens: the page asks for one at the moment of the tap (GET /winhelp/token, `http::same_page`) and returns it with the Start
//! request. A token is good once, for `LIFE` seconds, so an open page holds none that can go stale. A new token never pushes out a
//! live one: with `MAX` open, the next request is refused until one is used or expires. A program on this PC that keeps asking can
//! so keep Start from working as long as it goes on; that is not defended (review 3).

use crate::Mono;

/// Seconds, on the monotonic clock (review 4, 2).
pub const LIFE: u64 = 60;
/// Tokens alive at once.
pub const MAX: usize = 64;

/// 16 bytes from the system's random source.
#[cfg(windows)]
fn random16() -> Result<[u8; 16], String> {
    crate::win::random16()
}

#[cfg(not(windows))]
fn random16() -> Result<[u8; 16], String> {
    use std::io::Read as _;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(b)
}

#[derive(Default)]
pub struct Tokens {
    live: Vec<(String, Mono)>,
}

impl Tokens {
    pub fn issue(&mut self, now: Mono) -> Result<String, String> {
        let t: String = random16()?.iter().map(|b| format!("{b:02x}")).collect();
        self.live.retain(|(_, at)| now.secs_after(*at) < LIFE);
        if self.live.len() >= MAX {
            return Err(format!("{MAX} requests are open (each for {LIFE} s); try again in a minute"));
        }
        self.live.push((t.clone(), now));
        Ok(t)
    }

    /// True once for a live token; the token is then gone.
    pub fn take(&mut self, t: &str, now: Mono) -> bool {
        self.live.retain(|(_, at)| now.secs_after(*at) < LIFE);
        match self.live.iter().position(|(x, _)| x == t) {
            Some(i) => {
                self.live.remove(i);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_use_and_expiry() {
        let mut ts = Tokens::default();
        let a = ts.issue(Mono::at(100)).unwrap();
        assert_eq!(a.len(), 32);
        assert!(!ts.take("nope", Mono::at(100)));
        assert!(ts.take(&a, Mono::at(101)));
        assert!(!ts.take(&a, Mono::at(101)), "a token is good once");
        let b = ts.issue(Mono::at(100)).unwrap();
        assert!(!ts.take(&b, Mono::at(100 + LIFE)), "an old token is refused");
        assert_ne!(ts.issue(Mono::at(1)).unwrap(), ts.issue(Mono::at(1)).unwrap());
    }

    /// Review 2, R9: 64 more requests do not push out a live token; the 65th is refused instead.
    #[test]
    fn a_flood_never_evicts_a_live_token() {
        let mut ts = Tokens::default();
        let mine = ts.issue(Mono::at(0)).unwrap();
        let mut refused = 0;
        for _ in 0..MAX {
            if ts.issue(Mono::at(1)).is_err() {
                refused += 1;
            }
        }
        assert_eq!(refused, 1);
        assert!(ts.take(&mine, Mono::at(2)), "the first token still works");
        assert!(ts.issue(Mono::at(LIFE + 2)).is_ok(), "expired ones free their places");
    }
}
