//! Expected answers: the order of the design's section 6, applied by hand to repositories built here with git.
use super::*;
use std::process::Command;

struct Fx {
    cfg: Config,
    repo: PathBuf,
}

fn sh(dir: &Path, script: &str) -> String {
    let o = Command::new("sh").args(["-ec", script]).current_dir(dir).env_remove("GIT_DIR").output().unwrap();
    assert!(o.status.success(), "{script}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

/// A clean clone whose HEAD is in its upstream, with `a.txt` and `b.txt` tracked.
fn fx(name: &str) -> Fx {
    let d = crate::core::testutil::scratch(&format!("notmoved_{name}"));
    // fallback: nothing to remove on a first run
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("state")).unwrap();
    sh(&d, "git init -q --bare origin.git && git clone -q origin.git repo 2>/dev/null && cd repo && git config user.email t@t && git config user.name t && echo a >a.txt && echo b >b.txt && git add . && git commit -qm c && git push -q -u origin HEAD");
    let home = d.display().to_string();
    let file = format!("state_dir = \"{home}/state\"\n");
    let cfg = Config::parse(Some(&file), "t.toml", &|k| (k == "HOME").then(|| home.clone())).unwrap();
    Fx { cfg, repo: d.join("repo") }
}

impl Fx {
    /// A waiting job of project `p` that fetches, on the repository's HEAD.
    fn rec(&self, extra: Value) -> JobRecord {
        let mut v = json!({"id": "1217-120000-aa01", "state": "waiting", "mem_wait": "full", "project": "p", "cmd": "true",
                           "cwd": self.repo.display().to_string(), "fetch": ["r*.json"], "commit": sh(&self.repo, "git rev-parse HEAD")});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        JobRecord::from_value(v).unwrap()
    }

    fn eligible(&self, machine: &str) {
        let p = eligibility_path(&self.cfg.state_dir, "p");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, json!({"machines": [{"machine": machine, "env": "h", "passed": 1.0, "here": "x", "there": "y"}]}).to_string()).unwrap();
    }

    fn decide(&self, extra: Value) -> Decision {
        decide(&self.cfg, &self.rec(extra), None, 1000.0)
    }

    fn stays(&self, extra: Value) -> NotMoved {
        match self.decide(extra) {
            Decision::Stays(why) => why,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_job_with_nothing_against_it_would_move_to_the_recorded_machine() {
    let f = fx("would");
    f.eligible("up");
    assert_eq!(f.decide(json!({})), Decision::WouldMove { machine: MachineName("up".into()) });
    assert_eq!(f.decide(json!({})).line(), "would move to up (moving is not built yet)");
}

#[test]
fn here_only() {
    let f = fx("here");
    assert_eq!(f.stays(json!({"here": true})), NotMoved::Here);
}

#[test]
fn check_score_review_and_timing_runs() {
    let f = fx("kinds");
    for (extra, run) in [(json!({"check": true}), RunKind::Check), (json!({"score": true}), RunKind::Score), (json!({"review": {"agent": "a"}}), RunKind::Review), (json!({"timing": true}), RunKind::Timing)] {
        assert_eq!(f.stays(extra), NotMoved::Run { run });
    }
}

#[test]
fn a_sealed_component_anywhere_the_job_names() {
    let f = fx("sealed");
    f.eligible("up");
    for (extra, path) in [(json!({"cmd": "python fit.py --truth=data/sealed/t.npz"}), "data/sealed/t.npz"), (json!({"fetch": ["sealed/*.json"]}), "sealed/*.json"), (json!({"out": "/w/sealed"}), "/w/sealed")] {
        assert_eq!(f.stays(extra), NotMoved::Sealed { path: path.into() });
    }
    assert!(matches!(f.decide(json!({"cmd": "python unsealed/x.py"})), Decision::WouldMove { .. }), "a component, not a substring");
}

#[test]
fn no_fetch() {
    let f = fx("nofetch");
    assert_eq!(f.stays(json!({"fetch": []})), NotMoved::NoFetch);
    assert_eq!(f.stays(json!({"fetch": null})), NotMoved::NoFetch);
}

#[test]
fn a_commit_that_is_not_pushed_with_the_fetch_age() {
    let f = fx("push");
    sh(&f.repo, "echo c >a.txt && git commit -qam d");
    let head = sh(&f.repo, "git rev-parse HEAD");
    let upstream = sh(&f.repo, "git rev-parse --abbrev-ref @{upstream}");
    // never fetched: a clone and a push write no FETCH_HEAD
    assert_eq!(f.stays(json!({})), NotMoved::NotPushed { push: PushGap::Ahead { commit: head.clone(), upstream: upstream.clone(), fetched_s: None } });
    sh(&f.repo, "git fetch -q");
    // no `touch`: its options for this differ between GNU and macOS
    let fetched = std::fs::File::options().write(true).open(f.repo.join(".git/FETCH_HEAD")).unwrap();
    fetched.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 3600)).unwrap();
    let why = f.stays(json!({}));
    let NotMoved::NotPushed { push: PushGap::Ahead { fetched_s: Some(age), .. } } = &why else { panic!("{why:?}") };
    assert!((10800..10900).contains(age), "{age}");
    assert_eq!(why.words(), format!("commit {} not pushed: not in {upstream} (last fetch 3h00m ago)", &head[..7]));
    sh(&f.repo, "git checkout -qb other");
    assert_eq!(f.stays(json!({})), NotMoved::NotPushed { push: PushGap::NoUpstream { commit: head } });
    assert_eq!(f.stays(json!({"commit": null, "commit_why": "not a git repository"})), NotMoved::NotPushed { push: PushGap::NoRepository });
}

#[test]
fn ignore_dirty_leaves_listed_files_out_and_the_reason_names_the_first_blocking_one() {
    let f = fx("dirty");
    f.eligible("up");
    std::fs::write(f.repo.join("untracked.txt"), "x").unwrap();
    assert!(matches!(f.decide(json!({})), Decision::WouldMove { .. }), "untracked files do not count");
    sh(&f.repo, "echo x >a.txt && echo x >b.txt");
    assert_eq!(f.stays(json!({})), NotMoved::DirtyTree { tree: TreeGap::Changed { file: "a.txt".into() } });
    std::fs::write(f.repo.join(PROJECT_FILE), "[autoon]\nignore_dirty = [\"a.txt\"]\n").unwrap();
    let why = f.stays(json!({}));
    assert_eq!(why, NotMoved::DirtyTree { tree: TreeGap::Changed { file: "b.txt".into() } });
    assert_eq!(why.words(), "tree not clean: b.txt");
    std::fs::write(f.repo.join(PROJECT_FILE), "[autoon]\nignore_dirty = [\"a.txt\", \"b.txt\"]\n").unwrap();
    assert!(matches!(f.decide(json!({})), Decision::WouldMove { .. }));
    std::fs::write(f.repo.join(PROJECT_FILE), "[autoon]\nignored = []\n").unwrap();
    assert!(matches!(f.stays(json!({})), NotMoved::DirtyTree { tree: TreeGap::Unreadable { why } } if why.contains("job.toml") && why.contains("ignored")));
}

#[test]
fn a_project_with_no_eligibility_record_or_a_broken_one() {
    let f = fx("eligible");
    let not = |eligible| NotMoved::NotEligible { project: "p".into(), eligible };
    assert_eq!(f.stays(json!({})), not(EligibleGap::NoRecord));
    f.eligible("banned");
    let mut cfg = f.cfg.clone();
    cfg.never_on = vec!["banned".into()];
    assert_eq!(decide(&cfg, &f.rec(json!({})), None, 1000.0), Decision::Stays(not(EligibleGap::NoMachine)));
    std::fs::write(eligibility_path(&f.cfg.state_dir, "p"), "{}").unwrap();
    assert!(matches!(f.stays(json!({})), NotMoved::NotEligible { eligible: EligibleGap::Unreadable { why }, .. } if why.contains("machines")));
}

#[test]
fn vpn_down_or_unknown_when_a_vpn_is_configured() {
    let mut f = fx("vpn");
    f.eligible("up");
    f.cfg.vpn = Some(crate::core::config::VpnConfig { process: Some("t".into()), interface: None, limit_s: None, signin_url: None, reconnect: None, view: None });
    assert!(matches!(f.stays(json!({})), NotMoved::VpnDown { why: Some(_) }), "no reading is not up");
    let seen = |up: bool| std::fs::write(f.cfg.state_dir.join("vpn.json"), json!({"session": {"up": up, "since": 900.0, "exact": true, "seen": 990.0}, "history": []}).to_string()).unwrap();
    seen(false);
    assert_eq!(f.stays(json!({})), NotMoved::VpnDown { why: None });
    seen(true);
    assert!(matches!(f.decide(json!({})), Decision::WouldMove { .. }));
}

#[test]
fn the_first_reason_that_applies_is_given() {
    let f = fx("order");
    sh(&f.repo, "echo x >a.txt && git commit -qam d && echo y >a.txt");
    // every stage 0 reason at once, then each removed in the order of section 6
    let mut extra = json!({"here": true, "check": true, "cmd": "cat sealed/x", "fetch": []});
    assert_eq!(f.stays(extra.clone()), NotMoved::Here);
    extra["here"] = json!(false);
    assert_eq!(f.stays(extra.clone()), NotMoved::Run { run: RunKind::Check });
    extra["check"] = json!(false);
    assert!(matches!(f.stays(extra.clone()), NotMoved::Sealed { .. }));
    extra["cmd"] = json!("true");
    assert_eq!(f.stays(extra.clone()), NotMoved::NoFetch);
    extra["fetch"] = json!(["r"]);
    assert!(matches!(f.stays(extra.clone()), NotMoved::NotPushed { .. }));
    sh(&f.repo, "git push -q");
    extra["commit"] = json!(sh(&f.repo, "git rev-parse HEAD"));
    assert!(matches!(f.stays(extra.clone()), NotMoved::DirtyTree { .. }));
    sh(&f.repo, "git checkout -q a.txt");
    assert!(matches!(f.stays(extra), NotMoved::NotEligible { .. }));
}

#[test]
fn a_reason_is_stored_only_when_due_and_only_for_a_job_waiting_here() {
    let f = fx("watch");
    let state = f.cfg.state();
    state.ensure_dirs().unwrap();
    let write = |rec: JobRecord| state.write_job(&state.lock_db().unwrap(), &mut rec.clone()).unwrap();
    let id = "1217-120000-aa01";
    let stored = || state.read_job(id).unwrap().get(KEY).cloned();
    write(f.rec(json!({})));
    Watch::new(Duration::from_secs(120), Duration::ZERO).tick(&f.cfg, &state, id, None).unwrap();
    assert_eq!(stored(), None, "not before the wait is old enough");
    let mut off = f.cfg.clone();
    off.autoon_reasons = false;
    Watch::new(Duration::ZERO, Duration::ZERO).tick(&off, &state, id, None).unwrap();
    assert_eq!(stored(), None, "switched off");
    write(f.rec(json!({"state": "running"})));
    Watch::new(Duration::ZERO, Duration::ZERO).tick(&f.cfg, &state, id, None).unwrap();
    assert_eq!(stored(), None, "a running job");
    write(f.rec(json!({"here": true})));
    let mut w = Watch::new(Duration::ZERO, Duration::from_secs(300));
    w.tick(&f.cfg, &state, id, None).unwrap();
    assert_eq!(stored().unwrap()["line"], "stays here: --here");
    assert_eq!(stored().unwrap()["decision"], json!({"decision": "stays", "kind": "here"}));
    let first = stored();
    write(state.read_job(id).map(|mut r| { r.set("here", false); r }).unwrap());
    w.tick(&f.cfg, &state, id, None).unwrap();
    assert_eq!(stored(), first, "at most every five minutes");
}
