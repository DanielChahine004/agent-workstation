//! The Claude plan gauges (design section 2, module `plan`): plan usage, tokens, usage breakdown, CLI sign-in, spend by project.
pub mod auth;
pub mod breakdown;
pub mod claude;
pub mod ledger;
pub mod poll;
pub mod projects;
pub mod spend;
pub mod tokens;
pub mod usage_text;
pub mod util;
#[cfg(test)]
pub mod testutil;

use std::sync::Arc;

/// Seconds since the epoch; tests inject their own.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub fn real_clock() -> Clock {
    Arc::new(crate::core::when::now)
}

use crate::cli::ctx::Ctx;
use crate::core::state::all_jobs;
use crate::core::when;
use crate::web::App;
use auth::CliAuth;
use breakdown::{Breakdown, BreakdownCtx, CtxFn};
use claude::{Claude, ClaudeCli, Login};
use ledger::Ledger;
use poll::PlanUsage;
use projects::Projects;
use serde_json::{Map, Value};
use spend::{Finished, Spend};
use tokens::TokenPanel;

/// The command line of `claude` when the configuration cannot say how to run it: every call says so.
struct Unconfigured(String);

impl Claude for Unconfigured {
    fn usage(&self) -> Result<String, String> {
        Err(self.0.clone())
    }
    fn version(&self) -> Result<String, String> {
        Err(self.0.clone())
    }
    fn auth_status(&self) -> Result<String, String> {
        Err(self.0.clone())
    }
    fn login(&self) -> Result<Login, String> {
        Err(self.0.clone())
    }
}

/// Everything the gauges keep, shared by the routes and the poll threads.
pub struct Plan {
    pub usage: PlanUsage,
    pub auth: CliAuth,
    pub tokens: TokenPanel,
    pub breakdown: Arc<Breakdown>,
    pub spend: Spend,
    projects: Arc<Projects>,
    /// Set when the Windows claude is configured but the folders its sessions write to are not: the breakdown would count fewer sessions.
    homes_error: Option<String>,
}

fn claude_of(ctx: &Ctx) -> Arc<dyn Claude> {
    let cfg = &ctx.cfg;
    let own = ctx.state.dir().join("plan-usage");
    match (&cfg.claude_win_exe, &cfg.claude_win_cwd) {
        (Some(exe), Some(cwd)) => Arc::new(ClaudeCli { exe: exe.clone(), cwd: cwd.into() }),
        (Some(_), None) => Arc::new(Unconfigured("claude_win_exe is set but claude_win_cwd (JOB_CLAUDE_WIN_CWD) is not: the Windows claude needs a folder on the Windows side to run in".into())),
        // the WSL `claude` is asked only when the configuration names it: Python always asks the Windows claude.exe, so a default
        // would quietly ask another program than the one whose answers the page is used to (stage 5 review F)
        (None, _) if cfg.claude_cmd_set => Arc::new(ClaudeCli { exe: cfg.claude_cmd.clone(), cwd: own }),
        (None, _) => Arc::new(Unconfigured("no `claude` is configured for the gauges: set claude_win_exe and claude_win_cwd (JOBS_CLAUDE_EXE and JOB_CLAUDE_WIN_CWD) for the Windows claude Python runs, or claude_cmd (JOBS_CLAUDE_WSL) for a claude on this side".into())),
    }
}

impl Plan {
    pub fn new(ctx: &Ctx) -> Plan {
        let st = &ctx.state;
        let dir = st.dir();
        let clock = real_clock();
        let zone = when::local_zone();
        let claude = claude_of(ctx);
        let projects = Arc::new(Projects::new(ctx.cfg.project_roots.clone(), ctx.cfg.opt_root.clone(), ctx.cfg.win_code.clone(), &ctx.home));
        let roots = ctx.cfg.claude_homes.iter().map(|h| h.join("projects")).collect();
        let ledger = Ledger::new(dir.join("token_ledger.json"), roots, dir.join("claude_bg_usage.jsonl"), clock.clone(), zone.clone(), Arc::clone(&projects));
        let started = std::time::Instant::now();
        let steady: Clock = Arc::new(move || started.elapsed().as_secs_f64());
        let home_name = ctx.home.file_name().expect("the home folder has a name").to_string_lossy().into_owned();
        let finished = || -> Result<Vec<Finished>, String> {
            let scan = all_jobs(st).map_err(|e| e.to_string())?;
            Ok(scan
                .jobs
                .iter()
                .filter(|r| !r.is_live())
                .filter_map(|r| match (r.f64("started"), r.f64("ended")) {
                    // fallback: a record with no cpu_sec used no CPU, as Python's `float(cpu_sec or 0)`
                    (Some(a), Some(b)) if a != 0.0 && b != 0.0 => Some(Finished { started: a, ended: b, project: r.str("project").map(String::from), cpu_sec: r.f64("cpu_sec").unwrap_or(0.0), gpu: r.bool("gpu") == Some(true) }),
                    _ => None,
                })
                .collect())
        };
        Plan {
            usage: PlanUsage::new(Arc::clone(&claude), dir.join("plan_usage.json"), clock.clone()),
            auth: CliAuth::new(claude, clock.clone()),
            tokens: TokenPanel::new(dir.join("tokenlog"), clock.clone()),
            breakdown: Arc::new(Breakdown::new(ledger, Arc::clone(&projects), &home_name, steady, clock.clone())),
            spend: Spend::new(dir.join("usage.json"), clock, zone, finished),
            projects,
            homes_error: (ctx.cfg.claude_win_exe.is_some() && !ctx.cfg.claude_homes_set).then(|| "claude_win_exe is set but claude_homes (JOB_CLAUDE_HOMES) is not: the sessions of the Windows claude write their transcripts to a folder on the Windows side, which the breakdown would leave out".to_string()),
        }
    }

    /// The status parts of the gauges: `cli_auth` always, `plan_usage` once there is a reading or an error.
    pub fn status_parts(&self, v: &mut Map<String, Value>) {
        v.insert("cli_auth".into(), self.auth.snapshot());
        if let Some(mut pu) = self.usage.snapshot() {
            let pace = self.usage.week_pace(&pu);
            pu["week_pace"] = pace;
            v.insert("plan_usage".into(), pu);
        }
    }

    /// `GET /api/tokens`: the JSON text, or why there is none.
    pub fn tokens_body(&self) -> Result<Vec<u8>, String> {
        self.tokens.get(|| Ok((self.usage.snapshot(), self.usage.history()?)))
    }

    /// What the usage breakdown needs besides the ledger: the plan reading and its readings, session titles from the agents list, and
    /// the projects each session has a heading in.
    pub fn breakdown_ctx(&self, app: &App) -> Result<BreakdownCtx, String> {
        if let Some(why) = &self.homes_error {
            return Err(why.clone());
        }
        let names = match app.latest() {
            Some(Ok(s)) => match s.v.get("agents").and_then(Value::as_array) {
                Some(agents) => agents
                    .iter()
                    .filter_map(|a| {
                        let id = a["id"].as_str().filter(|i| !i.is_empty())?;
                        Some((id.to_string(), a["name"].as_str().map(String::from)))
                    })
                    .collect(),
                // fallback: a sample with no agents list has no session titles, as Python
                None => Default::default(),
            },
            // fallback: no sample yet has no session titles, as Python
            _ => Default::default(),
        };
        let (homes, homes_skipped) = self.projects.session_homes(when::now());
        Ok(BreakdownCtx { plan: self.usage.snapshot(), history: self.usage.history()?, names, homes, homes_skipped })
    }

    /// `GET /api/usage-breakdown`: `(etag, body)` of the last answer; a refresh starts on its own thread when one is due.
    pub fn breakdown_answer(&self, app: &Arc<App>) -> (String, Vec<u8>) {
        let a = Arc::clone(app);
        let ctx: CtxFn = Arc::new(move || a.plan.breakdown_ctx(&a));
        self.breakdown.get(ctx)
    }
}

/// The two poll threads of the gauges: the plan-usage poll (`claude -p /usage`, only while a page is open) and the sign-in check.
pub fn start_threads(app: &Arc<App>) -> Result<(), String> {
    let a = Arc::clone(app);
    std::thread::Builder::new().name("plan-usage".into()).spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(5));
        a.plan.usage.tick(a.watched(when::now()));
    }).map_err(|e| format!("cannot start a thread: {e}"))?;
    if crate::core::state::is_shadow() {
        return Ok(()); // a preview starts no `claude`, so no sign-in check
    }
    let a = Arc::clone(app);
    std::thread::Builder::new().name("cli-auth-check".into()).spawn(move || loop {
        a.plan.auth.check(false);
        std::thread::sleep(std::time::Duration::from_secs(30));
    }).map_err(|e| format!("cannot start a thread: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;

    fn ctx(toml: &str) -> Ctx {
        let d = crate::core::testutil::scratch("plan-mod-claude");
        let home = d.display().to_string();
        let cfg = Config::parse(Some(&format!("state_dir = \"{home}/state\"\n{toml}")), "test", &|k| (k == "HOME").then(|| home.clone())).unwrap();
        Ctx::with_config(cfg, d)
    }

    #[test]
    fn no_claude_is_asked_unless_the_configuration_names_one() {
        // Python always runs the Windows claude.exe; a default WSL `claude` would answer for another program (stage 5 review F, high)
        let c = claude_of(&ctx(""));
        for why in [c.usage(), c.version(), c.auth_status()] {
            let e = why.unwrap_err();
            assert!(e.contains("no `claude` is configured") && e.contains("claude_win_exe") && e.contains("claude_cmd"), "{e}");
        }
        // the Windows exe without its folder: named
        let e = claude_of(&ctx("claude_win_exe = \"claude.exe\"\n")).usage().unwrap_err();
        assert!(e.contains("claude_win_cwd"), "{e}");
        // a claude named on purpose is asked (here a program that does not exist: the error is its own, not "not configured")
        let e = claude_of(&ctx("claude_cmd = \"/nonexistent/claude-for-the-test\"\n")).usage().unwrap_err();
        assert!(!e.contains("is configured"), "{e}");
    }

    #[test]
    fn the_breakdown_says_so_when_the_windows_claude_is_named_but_no_claude_home_is() {
        let p = Plan::new(&ctx("claude_win_exe = \"claude.exe\"\nclaude_win_cwd = \"C:\\\\x\"\n"));
        assert!(p.homes_error.as_deref().unwrap().contains("claude_homes"));
        let p = Plan::new(&ctx("claude_win_exe = \"claude.exe\"\nclaude_win_cwd = \"C:\\\\x\"\nclaude_homes = [\"/h/.claude\", \"/w/.claude\"]\n"));
        assert!(p.homes_error.is_none());
        assert!(Plan::new(&ctx("")).homes_error.is_none(), "no Windows claude, no demand");
    }
}
