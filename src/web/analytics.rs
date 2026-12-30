//! The last write of another tool's history file (`analytics_history`), for the dashboard to say its age once it is older than
//! `analytics_history_stale_after`: a collector that stops writing fails silently otherwise. One `metadata()` call at most every
//! [`TTL_S`].

use crate::core::config::Config;
use crate::core::fallback;
use crate::core::units::AnalyticsFile;
use std::io::ErrorKind;
use std::path::Path;

/// How long one reading of the file's time is reused.
const TTL_S: f64 = 60.0;

/// When the file was last written, in whole seconds since 1970 (whole, so that an unchanged file gives an unchanged status).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastWrite(pub u64);

/// The reading, kept between samples.
#[derive(Debug, Default)]
pub struct Analytics {
    /// `(taken at, the last write)`; no last write: no file, or one that could not be read.
    read: Option<(f64, Option<LastWrite>)>,
    /// The file has been read once, so from now on its absence is a fault even at the default place.
    seen: bool,
}

impl Analytics {
    /// The last write, only when it is older at `now` than the configured age.
    pub fn stale(&mut self, cfg: &Config, now: f64) -> Option<LastWrite> {
        let last = match self.read {
            Some((at, last)) if now - at < TTL_S => last,
            _ => {
                let last = self.look(&cfg.analytics_history);
                self.read = Some((now, last));
                last
            }
        };
        last.filter(|w| now - w.0 as f64 > cfg.analytics_stale_after.0.as_secs_f64())
    }

    fn look(&mut self, file: &AnalyticsFile) -> Option<LastWrite> {
        let (path, configured): (&Path, bool) = match file {
            AnalyticsFile::Configured(p) => (p, true),
            AnalyticsFile::Default(p) => (p, false),
        };
        let cause = match std::fs::metadata(path).and_then(|m| m.modified()) {
            Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => {
                    self.seen = true;
                    return Some(LastWrite(d.as_secs()));
                }
                Err(e) => format!("its time is before 1970: {e}"),
            },
            // not set and never there: there is nothing to watch on this machine
            Err(e) if e.kind() == ErrorKind::NotFound && !configured && !self.seen => return None,
            Err(e) => e.to_string(),
        };
        let shown = path.display().to_string();
        fallback::used_once(&shown, "analytics history", format!("{shown}: {cause}"), "no age line");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dir: &Path) -> Config {
        let file = format!("state_dir = '{}'\n", dir.display());
        Config::parse(Some(&file), "test.toml", &|k| (k == "HOME").then(|| dir.display().to_string())).unwrap()
    }

    fn write(path: &Path, at: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}\n").unwrap();
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn the_time_is_read_again_only_after_a_minute_and_a_vanished_file_is_said_once() {
        let dir = std::env::temp_dir().join(format!("analytics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = cfg(&dir);
        let file = dir.join("analytics/history.jsonl");
        let (old, now) = (1_000_000, 2_000_000.0);
        let mut a = Analytics::default();
        write(&file, old);
        assert_eq!(a.stale(&cfg, now), Some(LastWrite(old)));
        write(&file, now as u64);
        assert_eq!(a.stale(&cfg, now + 59.0), Some(LastWrite(old)));
        assert_eq!(a.stale(&cfg, now + 61.0), None);
        std::fs::remove_dir_all(&dir).unwrap();
        let before = fallback::own::count();
        assert_eq!(a.stale(&cfg, now + 122.0), None);
        assert_eq!(a.stale(&cfg, now + 183.0), None);
        assert_eq!(fallback::own::count(), before + 1);
    }
}
