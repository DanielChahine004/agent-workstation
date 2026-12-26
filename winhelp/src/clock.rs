//! The helper's two clocks. `Mono` lives in this module so that its field is private to it: only `Mono::since` (from a
//! `std::time::Instant`) and tests make one, and no other module can turn a wall-clock time into one (review 5, 3).

use crate::UnixSecs;

/// A moment on the monotonic clock, as whole seconds after the helper's own origin. Every wait and limit of the helper (the first
/// minute, the start wait, a token's life) is on this clock, so a change of the PC's clock moves none of them (review 4, 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mono(u64);

impl Mono {
    pub fn since(origin: std::time::Instant) -> Mono {
        Mono(origin.elapsed().as_secs())
    }
    /// Seconds from `earlier` to this moment; 0 if `earlier` is later.
    pub fn secs_after(self, earlier: Mono) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
    pub fn plus(self, secs: u64) -> Mono {
        Mono(self.0.saturating_add(secs))
    }
    #[cfg(test)]
    pub fn at(secs: u64) -> Mono {
        Mono(secs)
    }
}

/// One moment on both clocks: `wall` for the record and the page only, `mono` for every duration.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub wall: UnixSecs,
    pub mono: Mono,
}
