//! How often the sampler reads: fast while someone views the page, each second while there has lately been interest in its
//! next reading (`GET /api/cores`: `job ls`, `job top`; or the first status request of a page being opened), else slowly.
//! Interest is not viewing: it leaves `App`'s viewer mark alone. Only an opening page is owed a status build for it
//! (`status::Owed`).

use std::sync::Mutex;

/// Seconds between samples while someone watches, while there is interest, and while neither.
pub const FAST_S: f64 = 0.5;
pub const ASKED_S: f64 = 1.0;
pub const SLOW_S: f64 = 5.0;
/// One request keeps the sampler at [`ASKED_S`] this long.
pub const ASKED_FOR_S: f64 = 10.0;

/// The sampler's rhythm at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Watched,
    Asked,
    Unwatched,
}

impl Pace {
    /// Seconds to sleep before the next sample.
    pub fn secs(self) -> f64 {
        match self {
            Pace::Watched => FAST_S,
            Pace::Asked => ASKED_S,
            Pace::Unwatched => SLOW_S,
        }
    }
}

/// Until when the last question holds, in seconds since the epoch.
#[derive(Default)]
pub struct Interest(Mutex<f64>);

impl Interest {
    /// Note a question; true if none was holding (a sleeping sampler should wake).
    pub fn ask(&self, now: f64) -> bool {
        let mut until = self.0.lock().expect("interest lock");
        let lapsed = !holds(*until, now);
        *until = now + ASKED_FOR_S;
        lapsed
    }

    pub fn live(&self, now: f64) -> bool {
        holds(*self.0.lock().expect("interest lock"), now)
    }
}

/// Far more than [`ASKED_FOR_S`] left means the clock was set back: not held. The second of slack covers the rounding of
/// `now + ASKED_FOR_S - now`.
pub(super) fn holds(until: f64, now: f64) -> bool {
    let left = until - now;
    left > 0.0 && left <= ASKED_FOR_S + 1.0
}
