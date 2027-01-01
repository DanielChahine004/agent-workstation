//! The dashboard server (design sections 1, 2, 6): `job serve`. Modules point down only: `web` uses `cli` (commands the page
//! can press), `run` and `core`.
//!
//! One process: an HTTP pool answers from the latest sample; one sampler thread reads the machine and the jobs (every 0.5 s
//! while someone watches, every second for a while as a page is being opened, every 5 s otherwise: `pace`). Built so far: the page and its files, `/api/status` (jobs, machine, history,
//! headline, `auto_held`, `bad_records`, the `have` and `shave` deltas), the job buttons, `/api/log/`, `/api/job-news`. The sampler
//! thread also starts held jobs after an idle hour (`idle`), and the timer thread runs the nightly backup (`timers`, `backup`).

pub mod agents_api;
pub mod analytics;
pub mod asked;
pub mod apps;
pub mod away_wake;
pub mod assets;
pub mod add_machine;
pub mod backup;
pub mod claude_files;
pub mod cluster;
pub mod commands;
pub mod connector;
pub mod docs;
pub mod gpu_users;
pub mod health;
pub mod http;
pub mod idle;
pub mod jobviz;
pub mod labels;
pub mod local_chat;
pub mod machine;
pub mod nudge;
pub mod pace;
pub mod pagetoken;
pub mod plan;
pub mod pyurl;
pub mod repos;
pub mod review;
pub mod route_list;
pub mod routes;
pub mod sample;
pub mod server;
pub mod side;
pub mod setup;
pub mod skills;
pub mod status;
pub mod stop;
pub mod tell;
pub mod timers;
pub mod upstream;
pub mod usecount;
pub mod probe;
pub mod versions;
pub mod voice_act;
pub mod voice_question;
pub mod voice_guard;
pub mod vpn;
pub mod vpn_reconnect;
pub mod vpn_view;
pub mod waiting;
pub mod winscan;
pub mod workspaces;

use crate::cli::ctx::Ctx;
use crate::core::record::JobRecord;
use crate::core::state::{Scan, SharedJobs};
use crate::core::when;
use crate::run::backend::Backend;
use assets::Assets;
use sample::Sample;
use std::sync::{Arc, Condvar, Mutex};

/// Someone looked at `/api/status` within this many seconds: sample fast.
pub const VIEWER_S: f64 = 15.0;

pub struct App {
    pub ctx: Ctx,
    /// The Claude Code sessions: the scan, the hook endpoint, the screenshots.
    pub agents: Arc<crate::agents::scan::Agents>,
    /// One-use page tokens (`GET /api/nudge-template` hands them out).
    pub tokens: pagetoken::PageTokens,
    /// The Go card's folders, and what starts and watches a session (replaced in tests).
    pub go_paths: Arc<crate::gocard::GoPaths>,
    pub go_hooks: crate::gocard::Hooks,
    /// Opens a session link in the browser on this PC (replaced in tests).
    pub opener: Box<dyn Fn(&str) -> bool + Send + Sync>,
    pub assets: Assets,
    /// Project docs: the plans, Waiting items, chat, project pages, spec checklists (stage 5 part D).
    pub docs: Arc<docs::Docs>,
    /// The Claude plan gauges (stage 5, part F).
    pub plan: plan::Plan,
    /// When this process began, shown as `server_started`.
    pub started: f64,
    /// Nudges, chat replies and parking (stage 4, part C).
    pub nudge: nudge::Nudge,
    /// Disks, folder sizes, Windows drive scans, workspaces (stage 5, part G).
    pub storage: Arc<machine::Storage>,
    /// The CLAUDE.md map and the GitHub repositories list, for the phone connector (cached scans).
    pub claude_files: claude_files::ClaudeFiles,
    pub repos: repos::Repos,
    /// The Skills panel's cached count.
    pub skills: skills::Skills,
    /// What the user asked each session and what it answered.
    pub asked: asked::Asked,
    /// Which routes, tabs and sheets are used, counted by day.
    pub uses: usecount::Uses,
    pub probe: probe::Probe,
    /// The Apps tab: link tiles, folder apps and their add-on parts.
    pub apps: apps::Apps,
    /// The Map's cluster machines: `cluster_nodes` of the config at start, plus each machine added from the Setup page since.
    pub nodes: std::sync::RwLock<Vec<String>>,
    latest: Mutex<Option<Result<Arc<Sample>, String>>>,
    /// The built answer of `/api/status`, shared by every client.
    pub status: status::StatusCache,
    /// The parsed job records, shared with the sampler. Requests read them with [`App::records`].
    pub jobs: SharedJobs,
    viewed: Mutex<f64>,
    /// The last early status request of a page being opened, which is no viewer's.
    interest: pace::Interest,
    wake: (Mutex<bool>, Condvar),
    /// The upstream watch: GitHub poll, bug ledger, experimental build, CI triage (stage 5, part E).
    pub upstream: upstream::Upstream,
    /// The selector questions now held for a voice answer.
    pub voice_q: voice_question::Held,
    /// The sessions an away wake is being sent to now.
    pub away_sending: Mutex<std::collections::BTreeSet<String>>,
    /// The `[vpn]` reader; none without that table.
    pub vpn: Option<Arc<vpn::Vpn>>,
    /// The soft stop: every connection of `job serve`, and whether it is stopping.
    pub stop: Arc<stop::Stop>,
    /// Voice acts that ran and whose outcome could not be written, by id (`voice_act::unsaved`).
    pub voice_unsaved: Mutex<std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>>>,
}

impl App {
    pub fn new(ctx: Ctx) -> App {
        let places = Arc::new(crate::agents::project::Places::from_config(&ctx.cfg, &ctx.home));
        let agents = Arc::new(crate::agents::scan::Agents::new(places.clone(), ctx.state.clone()));
        let nudge = nudge::Nudge::new(&ctx);
        let docs = Arc::new(docs::Docs::new(&ctx));
        nudge.set_docs(Arc::new(nudge::WebDocs(docs.clone())));
        let go_paths = Arc::new(agents_api::go_paths(&ctx, &places));
        let go_hooks = crate::gocard::launch::real_hooks(go_paths.clone());
        let opener = agents_api::browser_opener(&places);
        let upstream = upstream::Upstream::new(&ctx.cfg, ctx.state.dir());
        let jobs = SharedJobs::default(); // record-scan: the server's one cache
        let plan = plan::Plan::new(&ctx, &jobs);
        let storage = Arc::new(machine::Storage::system(&ctx));
        labels::set_project_labels(&ctx.cfg.project_labels);
        {
            let places = places.clone();
            labels::set_main_project(Arc::new(move |n| places.main_project(n)));
        }
        App { status: Default::default(), jobs, stop: Default::default(), nudge, agents, tokens: pagetoken::PageTokens::new(), go_paths, go_hooks, opener, upstream, plan, storage, claude_files: Default::default(), repos: Default::default(), asked: asked::Asked::new(places.claude_homes.iter().map(|(_, p)| p.clone()).collect()), skills: skills::Skills::new(ctx.state.dir()), uses: usecount::Uses::load(ctx.state.dir()), probe: probe::Probe::new(ctx.state.dir()), apps: apps::Apps::new(&ctx.cfg), voice_q: voice_question::Held::new(ctx.cfg.tap_hold), voice_unsaved: Default::default(), away_sending: Default::default(), vpn: vpn::Vpn::new(&ctx.cfg).map(Arc::new), nodes: std::sync::RwLock::new(ctx.cfg.cluster_nodes.clone()), ctx, assets: Assets::load(), docs, started: when::now(), latest: Mutex::new(None), viewed: Mutex::new(0.0), interest: Default::default(), wake: (Mutex::new(false), Condvar::new()) }
    }

    /// Plugs the parts that need the whole app into each other: the upstream part sends its messages (CI triage, the wake-up, the Tell
    /// button) through the nudge delivery. Called once by `serve`; a server built without it fails each such send with a named reason.
    pub fn wire(self: &Arc<Self>) {
        self.upstream.courier.set(Arc::new(nudge::NudgeCourier(Arc::downgrade(self))));
    }

    /// The server's sampler, reading the job records through the cache the routes read.
    pub fn sampler(&self, now: f64) -> sample::Sampler {
        sample::Sampler::new(now, Arc::clone(&self.storage), self.jobs.clone()) // record-scan: the server's one cache
    }

    /// Every job record, oldest first: the one way a route reads them all (tools/check_record_scans.py).
    ///
    /// Freshness: as on disk when the call is made. Each call lists the folder and stats every record, and reads again each file
    /// whose inode, modification time, change time or size changed, and each file changed less than 2 s before it was last read
    /// (within that time a second write can leave all four the same). No answer is older than
    /// one read of all the files would give, by the sampler's period or otherwise: `/api/job-news`, `/api/tree/<p>`,
    /// `/api/setup` and `/api/commands` add 0 s of staleness. Before the sampler's first pass it reads the records itself. A file
    /// that cannot be read now is left out and named in `bad_files`.
    pub fn records(&self) -> Result<Scan<Arc<JobRecord>>, crate::core::Error> {
        self.jobs.current(&self.ctx.state)
    }

    /// The back-end.
    pub fn backend(&self) -> Result<&dyn Backend, String> {
        self.ctx.be().map(|b| b as &dyn Backend).map_err(|f| crate::cli::ctx::describe(&f))
    }

    pub fn latest(&self) -> Option<Result<Arc<Sample>, String>> {
        self.latest.lock().expect("latest lock").clone()
    }

    pub fn set_latest(&self, s: Result<Arc<Sample>, String>) {
        // fallback: a failed sample has no data for the chat to read
        if let Ok(sample) = &s {
            self.docs.step(&self.ctx, &sample.v); // the chat reads what changed in the plans and the jobs (rate limited)
        }
        *self.latest.lock().expect("latest lock") = Some(s);
    }

    /// Note a status request; true if nobody had looked for a while (the sampler should wake at once).
    pub fn viewer_seen(&self, now: f64) -> bool {
        let mut v = self.viewed.lock().expect("viewed lock");
        let stale = now - *v > VIEWER_S;
        *v = now;
        stale
    }

    /// Seconds since anybody last asked for the page's status; a very large number when nobody has.
    pub fn idle_for(&self, now: f64) -> f64 {
        now - *self.viewed.lock().expect("viewed lock")
    }

    pub fn watched(&self, now: f64) -> bool {
        now - *self.viewed.lock().expect("viewed lock") < VIEWER_S
    }

    /// Note the offline copy's early status request (a page is being opened, maybe never shown): the sampler reads each second
    /// for a while (`pace`), and the refresher owes one build from the next reading, unless someone watches (it then builds
    /// each second anyway). No viewer is marked.
    pub fn early_status_asked(&self, now: f64) {
        let watched = self.watched(now);
        // before the wake: the reading noted as old must not already be the one the wake brings
        if !watched {
            self.status.owe(self.latest(), now);
        }
        // wakes a sampler on its slow sleep
        if self.interest.ask(now) && !watched {
            self.wake();
        }
    }

    /// How often the sampler should read now.
    pub fn pace(&self, now: f64) -> pace::Pace {
        if self.watched(now) {
            pace::Pace::Watched
        } else if self.interest.live(now) {
            pace::Pace::Asked
        } else {
            pace::Pace::Unwatched
        }
    }

    pub fn wake(&self) {
        *self.wake.0.lock().expect("wake lock") = true;
        self.wake.1.notify_all();
    }

    /// Sleep until `secs` pass or `wake` is called.
    pub fn wait(&self, secs: f64) {
        let g = self.wake.0.lock().expect("wake lock");
        let (mut g, _) = self.wake.1.wait_timeout_while(g, std::time::Duration::from_secs_f64(secs), |w| !*w).expect("wake lock");
        *g = false;
    }
}
