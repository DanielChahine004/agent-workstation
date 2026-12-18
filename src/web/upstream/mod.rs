//! Upstream watch (stage 5, part E): the GitHub poll and its pictures (`github`, `pr`), the 15 minute upstream poll (`watch`), the
//! bug ledger and the experimental build (`ledger`), CI triage (`ci`), and the routes and status blocks they fill (`handlers`).
//! Everything outside the process (`gh`, Bugzilla, the ledger command, a session) is injected, so tests call none of them.

pub mod ci;
pub mod courier;
pub(crate) mod exec;
pub mod ghcli;
pub mod github;
pub mod handlers;
pub mod jv;
pub mod ledger;
pub mod pr;
pub mod watch;

use crate::core::config::Config;
use courier::{Courier, Delivery, Unwired};
use ghcli::{GhApi, GhCli};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, RwLock};

/// The default title of the session that gets the CI and wake-up messages.
pub const DEFAULT_OWNER: &str = "Upstream manager";

/// A courier that can be replaced after the server is built: the nudge code plugs in here (`App::wire`).
pub struct SharedCourier(RwLock<Arc<dyn Courier>>);

impl SharedCourier {
    pub fn set(&self, c: Arc<dyn Courier>) {
        *self.0.write().expect("courier lock") = c;
    }

    fn current(&self) -> Arc<dyn Courier> {
        Arc::clone(&self.0.read().expect("courier lock"))
    }
}

impl Courier for SharedCourier {
    fn say(&self, title: &str, text: &str, prefix: &str, edited: &str) -> (Delivery, String) {
        self.current().say(title, text, prefix, edited)
    }

    fn nudge(&self, agent: &Value, text: &str, kind: &str) -> Result<(), String> {
        self.current().nudge(agent, text, kind)
    }
}

pub struct Upstream {
    pub gh: Arc<github::GitHub>,
    pub watch: Arc<watch::UpstreamWatch>,
    pub ledger: ledger::BugLedger,
    pub exp_build_file: Option<std::path::PathBuf>,
    pub courier: Arc<SharedCourier>,
    pub last_tell: Mutex<Option<f64>>,
    /// Whether the ledger command is set: without it the upstream timer is not started.
    pub ledger_set: bool,
    /// The title of the session that owns the upstream news (the upstream manager).
    pub owner: String,
    gh_wake: (Mutex<bool>, Condvar),
}

impl Upstream {
    pub fn new(cfg: &Config, state_dir: &Path) -> Upstream {
        Upstream::with(cfg, state_dir, Arc::new(GhCli), Arc::new(watch::Ureq))
    }

    pub fn with(cfg: &Config, state_dir: &Path, api: Arc<dyn GhApi>, http: Arc<dyn watch::HttpGet>) -> Upstream {
        let courier = Arc::new(SharedCourier(RwLock::new(Arc::new(Unwired))));
        let owner = match &cfg.upstream_owner {
            Some(o) if !o.trim().is_empty() => o.trim().to_string(),
            _ => DEFAULT_OWNER.to_string(),
        };
        let triage = Arc::new(ci::CiTriage::live(state_dir, Arc::clone(&api), courier.clone(), owner.clone()));
        let cmd = cfg.bugs_ledger_cmd.clone();
        let watchlist: watch::Watchlist = {
            let cmd = cmd.clone();
            Box::new(move || {
                let argv = ledger::ledger_argv(cmd.as_deref(), "watchlist").map_err(|e| format!("cannot read the ledger: {e}"))?;
                let out = ledger::run_ledger(&argv, 30.0).map_err(|e| format!("cannot read the ledger: {e}"))?;
                Ok(watch::parse_watchlist(&out))
            })
        };
        Upstream {
            gh: Arc::new(github::GitHub::new(state_dir, Arc::clone(&api), Some(triage))),
            watch: Arc::new(watch::UpstreamWatch::new(state_dir, watchlist, api, http, courier.clone(), cfg.upstream_wake_session.clone())),
            ledger: ledger::BugLedger::new(cmd.as_deref()),
            exp_build_file: cfg.exp_build_file.clone(),
            courier,
            last_tell: Mutex::new(None),
            ledger_set: cmd.is_some(),
            owner,
            gh_wake: (Mutex::new(false), Condvar::new()),
        }
    }

    /// A page was opened: ask the GitHub poller for an extra poll when its data is over a minute old.
    pub fn wake_gh(&self) {
        *self.gh_wake.0.lock().expect("gh wake lock") = true;
        self.gh_wake.1.notify_all();
    }

    /// Sleep until `secs` pass or `wake_gh` is called; true when woken.
    fn wait_gh(&self, secs: f64) -> bool {
        let g = self.gh_wake.0.lock().expect("gh wake lock");
        let (mut g, _) = self.gh_wake.1.wait_timeout_while(g, std::time::Duration::from_secs_f64(secs), |w| !*w).expect("gh wake lock");
        std::mem::take(&mut *g)
    }
}
