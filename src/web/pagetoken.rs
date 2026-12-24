//! One-use page tokens (job.py `nudge_token_new`, `nudge_token_take`, `nudge_token_put`): `GET /api/nudge-template` hands one to the
//! dashboard page; the page sends it back with an action only the page may start (Go, New, a typed nudge, a chat reply). A token is
//! good for 30 minutes and for one use; at most 20 are kept. In memory only.

use crate::core::when;
use std::collections::HashMap;
use std::sync::Mutex;

const TOKEN_S: f64 = 1800.0;
const TOKEN_MAX: usize = 20;
/// How far the clock may step back between a token's making and its use (a WSL clock is corrected by about a second now and then).
const CLOCK_BACK_S: f64 = 5.0;

#[derive(Default)]
pub struct PageTokens {
    tokens: Mutex<HashMap<String, f64>>,
}

/// `secrets.token_urlsafe(24)`: 24 random bytes, URL-safe base64 without padding.
fn random_token() -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut b = [0u8; 24];
    crate::core::random::fill(&mut b).expect("the system gives random bytes");
    b.chunks(3).flat_map(|c| {
        let n = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        (0..4).map(move |i| A[((n >> (18 - 6 * i)) & 63) as usize] as char)
    }).collect()
}

impl PageTokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new token made at `now`.
    pub fn issue(&self, now: f64) -> String {
        let tok = random_token();
        let mut m = self.tokens.lock().expect("token lock");
        m.retain(|_, t| (-CLOCK_BACK_S..TOKEN_S).contains(&(now - *t)));
        m.insert(tok.clone(), now);
        while m.len() > TOKEN_MAX {
            let oldest = m.iter().min_by(|a, b| a.1.total_cmp(b.1)).map(|(k, _)| k.clone()).expect("the map is not empty");
            m.remove(&oldest);
        }
        tok
    }

    pub fn issue_now(&self) -> String {
        self.issue(when::now())
    }

    /// Removes a live token and returns the time it was made, else None: two requests cannot both use one token.
    pub fn take(&self, tok: Option<&str>, now: f64) -> Option<f64> {
        let tok = tok?;
        let mut m = self.tokens.lock().expect("token lock");
        let t = *m.get(tok)?;
        if !(-CLOCK_BACK_S..TOKEN_S).contains(&(now - t)) {
            return None;
        }
        m.remove(tok);
        Some(t)
    }

    /// Gives back a token `take` took, for a request that was refused.
    pub fn put(&self, tok: &str, t: f64) {
        self.tokens.lock().expect("token lock").insert(tok.to_string(), t);
    }

    /// Is the token live (not used up)?
    pub fn is_live(&self, tok: Option<&str>, now: f64) -> bool {
        tok.is_some_and(|t| self.tokens.lock().expect("token lock").get(t).is_some_and(|m| (-CLOCK_BACK_S..TOKEN_S).contains(&(now - *m))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_used_once_and_expires() {
        let p = PageTokens::new();
        let t = p.issue(1000.0);
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert!(p.is_live(Some(&t), 1100.0));
        assert_eq!(p.take(Some(&t), 1100.0), Some(1000.0));
        assert_eq!(p.take(Some(&t), 1100.0), None, "used once");
        p.put(&t, 1000.0);
        assert_eq!(p.take(Some(&t), 1000.0 + 1800.0), None, "good for 30 minutes");
        assert_eq!(p.take(Some("forged"), 1000.0), None);
        assert_eq!(p.take(None, 1000.0), None);
        let t = p.issue(1000.0);
        p.issue(998.9);
        assert_eq!(p.take(Some(&t), 998.9), Some(1000.0), "a clock that stepped back a second keeps the token");
    }

    #[test]
    fn at_most_twenty_are_kept_the_oldest_go_first() {
        let p = PageTokens::new();
        let first = p.issue(1000.0);
        for i in 1..=20 {
            p.issue(1000.0 + f64::from(i));
        }
        assert!(!p.is_live(Some(&first), 1030.0));
        assert_eq!(p.tokens.lock().unwrap().len(), 20);
    }
}
