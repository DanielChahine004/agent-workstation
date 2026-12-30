//! `job install` / `job uninstall` / `install.sh` on a scratch HOME. Nothing here touches the real systemd user units, the real
//! `~/.local/bin/job`, `loginctl`, `sudo` or `launchctl`: every service call runs with `--dry-run` (printed, not made).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Fx {
    dir: common::Tmp,
    home: PathBuf,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Every path under `root` with its content (folders as `<dir>`).
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, d: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            if p.is_dir() {
                out.insert(rel, "<dir>".into());
                walk(root, &p, out);
            } else {
                out.insert(rel, std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    m
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("install/{name}-{}-{n}", std::process::id()));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Fx { dir, home }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job_in_home(&self.home);
        for (k, _) in std::env::vars() {
            if k.starts_with("XDG_") {
                c.env_remove(k);
            }
        }
        c.args(args).current_dir(&self.dir).env("USER", "scratchuser").env("PATH", "/scratch/bin:/usr/bin").env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    /// A `file://` address of an installer script with this body.
    fn stub_installer(&self, body: &str) -> String {
        let p = self.dir.join("installer.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        format!("file://{}", p.display())
    }

    fn config(&self) -> PathBuf {
        self.home.join(".config/job/config.toml")
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// Linux only: systemd units
#[cfg(target_os = "linux")]
#[test]
fn systemd_round_trip_writes_the_files_and_leaves_home_as_before() {
    let fx = Fx::new("systemd");
    let before = snapshot(&fx.home);
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "systemd"]).env("JOB_PORT", "9123").env("JOB_RESERVE", "3").env("JOB_HOST_RESERVE", "4").env("JOBS_MEM_CAP", "2G").env("JOBRS_TEST_NCPU", "16").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.starts_with("job install: back-end systemd"), "{out}");
    for call in ["loginctl show-user scratchuser -p Linger --value", "systemctl --user daemon-reload", "systemctl --user enable --now jobs-dashboard.service jobs-memguard.service"] {
        assert!(out.contains(&format!("dry-run: would run: {call}")) || out.contains(call), "{call} missing:\n{out}");
    }
    let units = fx.home.join(".config/systemd/user");
    let slice = std::fs::read_to_string(units.join("jobs.slice")).unwrap();
    assert!(slice.contains("\nMemoryMax=2G\n"), "{slice}");
    // 16 CPUs stated, 4 kept for the host
    assert!(slice.contains("\nCPUQuota=1200%\n"), "{slice}");
    let dropin = std::fs::read_to_string(units.join("jobs-.slice.d/50-project-memory.conf")).unwrap();
    assert!(dropin.contains("MemoryLow=3G"), "{dropin}");
    let exe = common::job_path();
    let dash = std::fs::read_to_string(units.join("jobs-dashboard.service")).unwrap();
    assert!(dash.contains(&format!("ExecStart=\"{exe}\" serve\n")), "{dash}");
    assert!(dash.contains("Environment=\"PATH=/scratch/bin:/usr/bin\"\n"), "{dash}");
    assert!(dash.contains(&format!("Environment=\"JOB_CONFIG={}\"\n", fx.config().display())), "{dash}");
    assert!(dash.contains("localhost:9123"), "{dash}");
    let guard = std::fs::read_to_string(units.join("jobs-memguard.service")).unwrap();
    assert!(guard.contains(&format!("ExecStart=\"{exe}\" memguard\n")), "{guard}");
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    for line in ["port = 9123", "reserve_threads = 3", "mem_cap = \"2G\""] {
        assert!(cfg.contains(line), "{line} missing:\n{cfg}");
    }

    let o = fx.job(&["uninstall", "--dry-run"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("systemctl --user disable --now jobs-dashboard.service jobs-memguard.service"));
    assert_eq!(snapshot(&fx.home), before, "uninstall left something behind");
}

// Linux only: systemd units
#[cfg(target_os = "linux")]
#[test]
fn a_slice_on_a_machine_no_larger_than_the_reserve_allows_one_thread_and_says_so() {
    let fx = Fx::new("small");
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "systemd"]).env("JOB_HOST_RESERVE", "4").env("JOBRS_TEST_NCPU", "4").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let slice = std::fs::read_to_string(fx.home.join(".config/systemd/user/jobs.slice")).unwrap();
    assert!(slice.contains("\nCPUQuota=100%\n") && slice.contains("1 of 4 hardware threads (3 stay free)"), "{slice}");
    let err = text(&o.stderr);
    assert!(err.contains("fallback #") && err.contains("4 threads are to stay free, the machine has 4"), "{err}");
}

#[test]
fn systemd_unit_files_pass_systemd_analyze() {
    // `systemd-analyze verify` reads the files and starts nothing.
    if Command::new("systemd-analyze").arg("--version").output().is_err() {
        eprintln!("systemd-analyze is not installed: skipped");
        return;
    }
    let fx = Fx::new("analyze");
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "systemd"]).status.success());
    let u = fx.home.join(".config/systemd/user");
    let o = Command::new("systemd-analyze").args(["verify", "--user"]).arg(u.join("jobs-dashboard.service")).arg(u.join("jobs-memguard.service")).arg(u.join("jobs.slice")).output().unwrap();
    // PATH in the unit is a scratch one and the units live outside the real search path; only syntax errors matter here
    let err = text(&o.stderr);
    assert!(!err.contains("Unknown key") && !err.contains("Invalid") && !err.contains("Failed to parse"), "{err}");
}

#[test]
fn launchd_round_trip() {
    let fx = Fx::new("launchd");
    let before = snapshot(&fx.home);
    let o = fx.job(&["install", "--yes", "--dry-run", "--kind", "launchd"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("launchctl bootstrap gui/") && out.contains("local.job.dashboard.plist") && out.contains("local.job.memguard.plist"), "{out}");
    let dash = std::fs::read_to_string(fx.home.join("Library/LaunchAgents/local.job.dashboard.plist")).unwrap();
    assert!(dash.contains("<key>PATH</key><string>/scratch/bin:/usr/bin</string>"), "{dash}");
    assert!(dash.contains(&format!("<key>JOB_CONFIG</key><string>{}</string>", fx.config().display())), "{dash}");
    assert!(dash.contains(&format!("<string>{}</string><string>serve</string>", common::job_path())), "{dash}");
    let o = fx.job(&["uninstall", "--dry-run"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("launchctl bootout gui/"));
    assert_eq!(snapshot(&fx.home), before);
}

#[test]
fn posix_install_writes_only_the_config_and_starts_nothing_in_a_dry_run() {
    let fx = Fx::new("posix");
    let before = snapshot(&fx.home);
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "posix"]).env("JOB_BACKEND", "posix").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.starts_with("job install: back-end posix"), "{out}");
    assert_eq!(out.matches("would start detached").count(), 2, "{out}");
    assert!(fx.config().exists() && !fx.home.join(".config/systemd").exists());
    assert!(fx.job(&["uninstall", "--dry-run"]).status.success());
    assert_eq!(snapshot(&fx.home), before);
}

// Linux only: on macOS `job install` takes launchd or `--kind` and does not read JOB_BACKEND
#[cfg(target_os = "linux")]
#[test]
fn a_bad_backend_choice_is_an_error() {
    let fx = Fx::new("badkind");
    let o = fx.cmd(&["install", "--yes", "--dry-run"]).env("JOB_BACKEND", "upstart").output().unwrap();
    assert!(!o.status.success() && text(&o.stderr).contains("JOB_BACKEND=\"upstart\""), "{}", text(&o.stderr));
    let o = fx.job(&["install", "--yes", "--dry-run", "--kind", "upstart"]);
    assert!(!o.status.success() && text(&o.stderr).contains("--kind \"upstart\""), "{}", text(&o.stderr));
    assert!(snapshot(&fx.home).is_empty());
}

#[test]
fn install_refuses_to_overwrite_and_to_run_twice() {
    let fx = Fx::new("refuse");
    // a file this installer did not write
    let units = fx.home.join(".config/systemd/user");
    std::fs::create_dir_all(&units).unwrap();
    std::fs::write(units.join("jobs.slice"), "[Slice]\n# someone else's\n").unwrap();
    let before = snapshot(&fx.home);
    let o = fx.job(&["install", "--yes", "--dry-run", "--kind", "systemd"]);
    assert!(!o.status.success() && text(&o.stderr).contains("jobs.slice exists and was not written by job install"), "{}", text(&o.stderr));
    assert_eq!(snapshot(&fx.home), before, "a refused install wrote something");

    let fx = Fx::new("twice");
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "launchd"]).status.success());
    let mid = snapshot(&fx.home);
    let o = fx.job(&["install", "--yes", "--dry-run", "--kind", "launchd"]);
    assert!(!o.status.success() && text(&o.stderr).contains("already installed"), "{}", text(&o.stderr));
    assert_eq!(snapshot(&fx.home), mid);
}

#[test]
fn uninstall_keeps_a_folder_that_holds_other_files_and_one_that_existed() {
    let fx = Fx::new("keepdirs");
    let units = fx.home.join(".config/systemd/user");
    std::fs::create_dir_all(&units).unwrap(); // existed before install: must stay
    let before = snapshot(&fx.home);
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "systemd"]).status.success());
    std::fs::write(units.join("jobs-.slice.d/mine.conf"), "x").unwrap();
    assert!(fx.job(&["uninstall", "--dry-run"]).status.success());
    let mut want = before.clone();
    want.insert(".config/systemd/user/jobs-.slice.d".into(), "<dir>".into());
    want.insert(".config/systemd/user/jobs-.slice.d/mine.conf".into(), "x".into());
    assert_eq!(snapshot(&fx.home), want);
}

#[test]
fn uninstall_without_install_is_an_error() {
    let fx = Fx::new("nothing");
    let o = fx.job(&["uninstall", "--dry-run"]);
    assert!(!o.status.success() && text(&o.stderr).contains("nothing to remove"), "{}", text(&o.stderr));
}

#[test]
fn shadow_mode_refuses_install_and_uninstall_and_writes_nothing() {
    let fx = Fx::new("shadow");
    for args in [&["install", "--yes", "--dry-run", "--kind", "systemd"][..], &["uninstall", "--dry-run"][..]] {
        let o = fx.cmd(args).env("JOB_SHADOW", "1").output().unwrap();
        assert!(!o.status.success() && text(&o.stderr).contains("refused in shadow mode"), "{args:?}: {}", text(&o.stderr));
    }
    assert!(snapshot(&fx.home).is_empty());
}

#[test]
fn without_a_terminal_the_defaults_are_used() {
    if Command::new("setsid").arg("--version").output().is_err() {
        eprintln!("setsid is not installed: skipped");
        return;
    }
    let fx = Fx::new("notty");
    // `setsid -w` drops the controlling terminal, so /dev/tty cannot be opened
    let o = Command::new("setsid")
        .args(["-w", common::job_path(), "install", "--dry-run", "--kind", "launchd"])
        .env_clear()
        .env("HOME", &fx.home)
        .env("PATH", "/usr/bin")
        .env("JOB_PORT", "9222")
        .env("JOBS_MEM_CAP", "4G")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(!text(&o.stdout).contains("no terminal"), "a default run says nothing about a terminal: {}", text(&o.stdout));
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    assert!(cfg.contains("port = 9222") && cfg.contains("mem_cap = \"4G\""), "{cfg}");
}

// Linux only: hangs on the macOS runner (the pty prompts never appear there); not yet understood
#[cfg(target_os = "linux")]
#[test]
fn answers_come_from_the_terminal() {
    // A pseudo-terminal gives the child a controlling terminal; the script types the three answers.
    let fx = Fx::new("pty");
    let script = r#"
import os, pty, sys, time
pid, fd = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
buf = b""
for ans in (b"9555\n", b"4\n", b"3G\n"):
    while buf.count(b"]: ") < (1 + (ans == b"4\n") + 2 * (ans == b"3G\n")):
        buf += os.read(fd, 4096)
    os.write(fd, ans)
while True:
    try:
        d = os.read(fd, 4096)
    except OSError:
        break
    if not d:
        break
    buf += d
_, st = os.waitpid(pid, 0)
sys.stdout.write(buf.decode())
sys.exit(os.waitstatus_to_exitcode(st))
"#;
    let o = Command::new("python3")
        .args(["-I", "-c", script, common::job_path(), "install", "--ask", "--dry-run", "--kind", "launchd"])
        .env_clear()
        .env("HOME", &fx.home)
        .env("PATH", "/usr/bin")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let out = text(&o.stdout);
    for q in ["dashboard port [8765]: ", "threads kept free for the machine [2]: ", "memory cap for all jobs (e.g. 12G) ["] {
        assert!(out.contains(q), "{q} not asked:\n{out}");
    }
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    for line in ["port = 9555", "reserve_threads = 4", "mem_cap = \"3G\""] {
        assert!(cfg.contains(line), "{line}:\n{cfg}");
    }
}

fn uname(f: &str) -> String {
    text(&Command::new("uname").arg(f).output().unwrap().stdout).trim().to_string()
}

fn asset_name() -> String {
    // install.sh names the CPU aarch64 where uname says arm64 (macOS)
    let arch = uname("-m");
    let arch = if arch == "arm64" { "aarch64".to_string() } else { arch };
    format!("job-{}-{}", arch, uname("-s").to_lowercase())
}

fn sha256(path: &Path) -> String {
    // macOS has `shasum`, not `sha256sum`
    let o = if cfg!(target_os = "linux") { Command::new("sha256sum").arg(path).output().unwrap() } else { Command::new("shasum").args(["-a", "256"]).arg(path).output().unwrap() };
    text(&o.stdout).split_whitespace().next().unwrap().to_string()
}

/// A release folder served by file://, holding `body` as the asset and its checksum file (`sum` = None writes no checksum file).
fn release(fx: &Fx, body: &[u8], sum: Option<&str>) -> String {
    let rel = fx.dir.join("release");
    let _ = std::fs::remove_dir_all(&rel);
    std::fs::create_dir_all(&rel).unwrap();
    let asset = rel.join(asset_name());
    std::fs::write(&asset, body).unwrap();
    let real = sha256(&asset);
    if let Some(s) = sum {
        let h = if s == "real" { real } else { s.to_string() };
        std::fs::write(rel.join(format!("{}.sha256", asset_name())), format!("{h}  {}\n", asset_name())).unwrap();
    }
    format!("file://{}", rel.display())
}

fn run_sh(fx: &Fx, url: &str, extra: &[&str]) -> Output {
    let sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    Command::new("sh").arg(&sh).args(extra).env_clear().env("HOME", &fx.home).env("PATH", "/usr/bin:/bin").env("JOB_RELEASE_URL", url).output().unwrap()
}

fn stand_in(fx: &Fx) -> Vec<u8> {
    format!("#!/bin/sh\ncase \"$1\" in --version) echo 'job 0.0.0' ;; *) echo \"called: $*\" > '{}' ;; esac\n", fx.dir.join("called.txt").display()).into_bytes()
}

#[test]
fn install_sh_puts_the_binary_in_place_and_runs_install() {
    let fx = Fx::new("installsh");
    let sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let syntax = Command::new("sh").arg("-n").arg(&sh).output().unwrap();
    assert!(syntax.status.success(), "{}", text(&syntax.stderr));
    let url = release(&fx, &stand_in(&fx), Some("real"));
    let o = run_sh(&fx, &url, &["--yes", "--dry-run"]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let bin = fx.home.join(".local/bin/job");
    assert!(bin.exists() && std::os::unix::fs::PermissionsExt::mode(&bin.metadata().unwrap().permissions()) & 0o111 != 0);
    assert_eq!(std::fs::read_to_string(fx.dir.join("called.txt")).unwrap().trim(), "called: install --yes --dry-run");
    // no download temp file is left next to the binary
    let left: Vec<_> = std::fs::read_dir(fx.home.join(".local/bin")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, vec![std::ffi::OsString::from("job")]);
    // a release folder with no asset for this machine is an error that names the asset
    let o = run_sh(&fx, &format!("file://{}", fx.dir.join("empty").display()), &[]);
    assert!(!o.status.success() && text(&o.stderr).contains(&asset_name()), "{}", text(&o.stderr));
}

/// A working binary is in place; the download is bad in the way `body`/`sum` say; install.sh must stop and leave the old binary untouched.
fn bad_download_keeps_the_old_binary(name: &str, body: &[u8], sum: Option<&str>, says: &str) {
    let fx = Fx::new(name);
    let bin = fx.home.join(".local/bin/job");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, "#!/bin/sh\necho old\n").unwrap();
    let url = release(&fx, body, sum);
    let o = run_sh(&fx, &url, &["--yes", "--dry-run"]);
    let err = text(&o.stderr);
    assert!(!o.status.success(), "install.sh went on:\n{}{}", text(&o.stdout), err);
    assert!(err.contains(says), "want {says:?} in:\n{err}");
    assert_eq!(std::fs::read_to_string(&bin).unwrap(), "#!/bin/sh\necho old\n", "the old binary was replaced");
    let left: Vec<_> = std::fs::read_dir(bin.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, vec![std::ffi::OsString::from("job")], "a temp file stayed");
}

#[test]
fn install_sh_stops_on_a_download_that_is_not_a_program() {
    // a rate-limit page whose checksum matches itself: only the run check catches it
    bad_download_keeps_the_old_binary("sh_html", b"<html>Rate limited</html>\n", Some("real"), "does not run");
}

#[test]
fn install_sh_stops_on_an_empty_download() {
    bad_download_keeps_the_old_binary("sh_empty", b"", Some("real"), "empty");
}

#[test]
fn install_sh_stops_on_a_checksum_mismatch() {
    let fx = Fx::new("sh_sum_probe");
    let good = stand_in(&fx);
    drop(fx);
    bad_download_keeps_the_old_binary("sh_sum", &good, Some(&"0".repeat(64)), "checksum");
}

#[test]
fn install_sh_stops_when_the_release_has_no_checksum() {
    let fx = Fx::new("sh_nosum_probe");
    let good = stand_in(&fx);
    drop(fx);
    bad_download_keeps_the_old_binary("sh_nosum", &good, None, ".sha256");
}

fn posix_install(fx: &Fx) {
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "posix"]).env("JOB_BACKEND", "posix").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
}

#[test]
fn uninstall_leaves_a_log_install_did_not_create_and_purge_removes_only_what_install_created() {
    let fx = Fx::new("purge");
    let state = fx.home.join(".local/state/job");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("dashboard.log"), "OLD LOG I OWN").unwrap();
    posix_install(&fx);
    // the real run creates memguard.log and the two pid files after the install step (dry run starts nothing)
    std::fs::write(state.join("memguard.log"), "new").unwrap();
    std::fs::write(state.join("dashboard.pid"), "999999999").unwrap();
    let o = fx.job(&["uninstall", "--dry-run"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(state.join("dashboard.log").exists() && state.join("memguard.log").exists() && state.join("dashboard.pid").exists(), "uninstall without --purge removed logs or pid files");
    assert!(!fx.config().exists());
}

#[test]
fn purge_removes_the_logs_and_pid_files_install_created_but_never_an_older_log() {
    let fx = Fx::new("purge2");
    let state = fx.home.join(".local/state/job");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("dashboard.log"), "OLD LOG I OWN").unwrap();
    posix_install(&fx);
    std::fs::write(state.join("memguard.log"), "new").unwrap();
    std::fs::write(state.join("memguard.pid"), "999999999").unwrap();
    let o = fx.job(&["uninstall", "--dry-run", "--purge"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(std::fs::read_to_string(state.join("dashboard.log")).unwrap(), "OLD LOG I OWN");
    assert!(!state.join("memguard.log").exists() && !state.join("memguard.pid").exists());
}

#[test]
fn install_refuses_a_pid_file_that_exists() {
    let fx = Fx::new("oldpid");
    let state = fx.home.join(".local/state/job");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("dashboard.pid"), "1").unwrap();
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "posix"]).env("JOB_BACKEND", "posix").output().unwrap();
    assert!(!o.status.success() && text(&o.stderr).contains("dashboard.pid"), "{}", text(&o.stderr));
    assert!(!fx.config().exists(), "install wrote before it refused");
}

#[test]
fn launchd_logs_are_removed_by_purge_with_the_folder_install_made() {
    let fx = Fx::new("launchdlogs");
    let before = snapshot(&fx.home);
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "launchd"]).status.success());
    let state = fx.home.join(".local/state/job");
    std::fs::write(state.join("dashboard.log"), "x").unwrap();
    std::fs::write(state.join("memguard.log"), "x").unwrap();
    let o = fx.job(&["uninstall", "--dry-run", "--purge"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(snapshot(&fx.home), before);
}

/// A scratch bin folder whose `systemctl` fails on `disable` the way systemd does for a unit that does not exist.
fn fake_systemctl(fx: &Fx) -> String {
    let bin = fx.dir.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let f = bin.join("systemctl");
    job::core::exe::write_exe(&f, "#!/bin/sh\ncase \"$*\" in *disable*) echo 'Failed to disable unit: Unit file jobs-dashboard.service does not exist.' >&2; exit 1 ;; esac\nexit 0\n", 0o755).unwrap();
    format!("{}:/usr/bin", bin.display())
}

#[test]
fn uninstall_undoes_an_install_that_stopped_before_the_services_were_written() {
    let fx = Fx::new("half");
    let before = snapshot(&fx.home);
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "systemd"]).status.success());
    let units = fx.home.join(".config/systemd/user");
    std::fs::remove_file(units.join("jobs-dashboard.service")).unwrap();
    std::fs::remove_file(units.join("jobs-memguard.service")).unwrap();
    let path = fake_systemctl(&fx);
    let o = fx.cmd(&["uninstall"]).env("PATH", path).output().unwrap();
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(text(&o.stdout).contains("not loaded"), "the skipped disable is not logged:\n{}", text(&o.stdout));
    assert_eq!(snapshot(&fx.home), before);
}

#[test]
fn uninstall_still_fails_when_disable_fails_for_a_unit_that_is_installed() {
    let fx = Fx::new("halfno");
    assert!(fx.job(&["install", "--yes", "--dry-run", "--kind", "systemd"]).status.success());
    let path = fake_systemctl(&fx);
    let o = fx.cmd(&["uninstall"]).env("PATH", path).output().unwrap();
    assert!(!o.status.success() && text(&o.stderr).contains("disable"), "{}", text(&o.stderr));
    assert!(fx.config().exists(), "files were removed after a failed disable");
}

#[test]
fn yes_skips_the_questions_but_keeps_the_terminal_for_linger() {
    let fx = Fx::new("yestty");
    let script = r#"
import os, pty, sys
pid, fd = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
buf = b""
while True:
    try:
        d = os.read(fd, 4096)
    except OSError:
        break
    if not d:
        break
    buf += d
_, st = os.waitpid(pid, 0)
sys.stdout.write(buf.decode())
sys.exit(os.waitstatus_to_exitcode(st))
"#;
    let o = Command::new("python3")
        .args(["-I", "-c", script, common::job_path(), "install", "--yes", "--dry-run", "--kind", "systemd"])
        .env_clear()
        .env("HOME", &fx.home)
        .env("USER", "scratchuser")
        .env("PATH", "/usr/bin")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("terminal: yes"), "linger was told there is no terminal:\n{out}");
    assert!(!out.contains("dashboard port ["), "--yes asked a question:\n{out}");
}

#[test]
fn version_flag_prints_the_version() {
    let o = common::job_in_home(&common::tmp("install/version")).arg("--version").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).trim(), format!("job {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn install_ends_with_the_dashboard_address() {
    let fx = Fx::new("lastline");
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "posix"]).env("JOB_BACKEND", "posix").env("JOB_PORT", "9123").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).lines().last(), Some("http://localhost:9123"), "{}", text(&o.stdout));
}

#[test]
fn a_real_posix_install_starts_the_dashboard_and_ends_with_its_address() {
    let fx = Fx::new("firstrun");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    // PATH has no browser opener (the scratch PATH names none that exists); the install still succeeds and prints the address
    // Claude Code's installer is a stub that leaves a mark file: the real one never runs here
    let stub = fx.stub_installer("echo ran > \"$HOME/claude_stub_ran\"");
    // the installer pipes into `bash`, which is /bin/bash on macOS and so needs /bin on the PATH
    let o = fx.cmd(&["install", "--kind", "posix"]).env("PATH", "/scratch/bin:/usr/bin:/bin").env("JOB_PORT", port.to_string()).env("JOBRS_TEST_UNITS", "1").env("JOB_SETUP_INSTALLER_URL", &stub).output().unwrap();
    let out = text(&o.stdout);
    assert!(fx.home.join("claude_stub_ran").exists(), "the installer did not run:\n{out}");
    assert!(out.contains("Claude Code installed"), "{out}");
    let url = format!("http://localhost:{port}");
    let stop = |fx: &Fx| {
        let u = fx.job(&["uninstall", "--purge"]);
        assert!(u.status.success(), "{}", text(&u.stderr));
    };
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    assert_eq!(out.lines().last(), Some(url.as_str()), "{out}");
    let reply = Command::new("curl").args(["-s", "-o", "/dev/null", "-w", "%{http_code}", &format!("{url}/")]).output().unwrap();
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    stop(&fx);
    assert_eq!(text(&reply.stdout), "200", "the dashboard did not answer");
    assert!(!cfg.contains("python_cli") && !cfg.contains("/mnt/"), "{cfg}");
}

#[test]
fn commands_not_built_are_hidden_without_python_cli_and_listed_with_it() {
    let fx = Fx::new("hidden");
    let h = fx.job(&["--help"]);
    let t = text(&h.stdout);
    for c in ["connector", "upstream", "approval", "workflows", "plan", "page", "nudge", "watchdog", "backup"] {
        assert!(!t.contains(&format!(",{c},")) && !t.contains(&format!("\n    {c} ")), "{c} shown: {t}");
        let o = fx.job(&[c]);
        assert!(!o.status.success() && text(&o.stderr).contains("python_cli"), "{c}: {}", text(&o.stderr));
    }
    let o = fx.cmd(&["--help"]).env("JOB_PYTHON_CLI", "true").output().unwrap();
    assert!(text(&o.stdout).contains(",backup,"), "{}", text(&o.stdout));
}

#[test]
fn nothing_is_asked_and_yes_is_still_accepted() {
    let fx = Fx::new("noask");
    for args in [&["install", "--dry-run", "--kind", "launchd"][..], &["install", "-y", "--dry-run", "--kind", "launchd"][..]] {
        let _ = std::fs::remove_dir_all(fx.home.join(".config"));
        let _ = std::fs::remove_dir_all(fx.home.join("Library"));
        let o = fx.job(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
        assert!(!text(&o.stdout).contains("]: "), "{args:?} asked:\n{}", text(&o.stdout));
    }
}

#[test]
fn ask_without_a_terminal_is_an_error() {
    if Command::new("setsid").arg("--version").output().is_err() {
        eprintln!("setsid is not installed: skipped");
        return;
    }
    let fx = Fx::new("asknotty");
    let o = Command::new("setsid").args(["-w", common::job_path(), "install", "--ask", "--dry-run", "--kind", "launchd"]).env_clear().env("HOME", &fx.home).env("PATH", "/usr/bin").output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("--ask needs a terminal"), "{}", text(&o.stderr));
}

#[test]
fn a_busy_default_port_gives_the_next_free_one_and_says_so() {
    let fx = Fx::new("busyport");
    let (a, port) = loop {
        let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = a.local_addr().unwrap().port();
        if port < 65000 {
            break (a, port);
        }
    };
    let o = fx.cmd(&["install", "--dry-run", "--kind", "launchd"]).env("JOB_PORT", port.to_string()).output().unwrap();
    drop(a);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains(&format!("port {port} is in use; the dashboard will use port")), "{out}");
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    assert!(!cfg.contains(&format!("port = {port}\n")), "{cfg}");
    let used: u16 = cfg.lines().find_map(|l| l.strip_prefix("port = ")).unwrap().parse().unwrap();
    assert!(used > port && used <= port + 50, "{cfg}");
    assert_eq!(out.lines().last(), Some(format!("http://localhost:{used}").as_str()), "{out}");
}

#[test]
fn claude_code_is_installed_unless_told_not_to() {
    let fx = Fx::new("claudeflag");
    let o = fx.job(&["install", "--dry-run", "--kind", "launchd"]);
    assert!(text(&o.stdout).contains("would install Claude Code if it is missing: curl -fsSL https://claude.ai/install.sh | bash"), "{}", text(&o.stdout));
    assert!(text(&o.stdout).contains("/#setup"), "{}", text(&o.stdout));
    let u = fx.job(&["uninstall", "--dry-run"]);
    assert!(u.status.success(), "{}", text(&u.stderr));
    let o = fx.job(&["install", "--no-claude", "--dry-run", "--kind", "launchd"]);
    assert!(!text(&o.stdout).contains("Claude Code"), "{}", text(&o.stdout));
    let u = fx.job(&["uninstall", "--dry-run"]);
    assert!(u.status.success(), "{}", text(&u.stderr));
    let o = fx.cmd(&["install", "--dry-run", "--kind", "launchd"]).env("JOB_NO_CLAUDE", "1").output().unwrap();
    assert!(!text(&o.stdout).contains("Claude Code"), "{}", text(&o.stdout));
}

#[test]
fn a_failed_claude_install_does_not_fail_the_install() {
    let fx = Fx::new("claudefail");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let stub = fx.stub_installer("echo 'the installer broke' >&2; exit 7");
    let o = fx.cmd(&["install", "--kind", "posix", "--no-open"]).env("JOB_PORT", port.to_string()).env("JOBRS_TEST_UNITS", "1").env("JOB_SETUP_INSTALLER_URL", &stub).output().unwrap();
    let out = text(&o.stdout);
    let u = fx.job(&["uninstall", "--purge"]);
    assert!(u.status.success(), "{}", text(&u.stderr));
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    assert!(out.contains("Claude Code was not installed") && out.contains("press Install on the Setup page"), "{out}");
    assert_eq!(out.lines().last(), Some(format!("http://localhost:{port}").as_str()), "{out}");
}

/// A `curl` that records the address it was asked for and fails, so no network is touched.
fn fake_curl(fx: &Fx) -> PathBuf {
    let bin = fx.dir.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let c = bin.join("curl");
    job::core::exe::write_exe(&c, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 22\n", fx.dir.join("curl_args.txt").display()), 0o755).unwrap();
    bin
}

fn sh_with(fx: &Fx, args: &[&str]) -> (Output, String) {
    let bin = fake_curl(fx);
    let sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let o = Command::new("sh").arg(&sh).args(args).env_clear().env("HOME", &fx.home).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
    let asked = std::fs::read_to_string(fx.dir.join("curl_args.txt")).unwrap_or_default();
    (o, asked)
}

#[test]
fn install_sh_takes_a_version_and_a_repository_and_names_no_fixed_one_in_a_fork() {
    let fx = Fx::new("shrepo");
    let asset = asset_name();
    // default: the repository written in the script, the latest release
    let (o, asked) = sh_with(&fx, &[]);
    assert!(!o.status.success() && asked.contains(&format!("https://github.com/DanielChahine004/agent-workstation/releases/latest/download/{asset}")), "{asked}");
    // --version and --repo (both spellings) choose the folder of the release
    let _ = std::fs::remove_file(fx.dir.join("curl_args.txt"));
    let (_, asked) = sh_with(&fx, &["--version", "v0.3.0-lab.1", "--repo=someone/lab", "--yes"]);
    assert!(asked.contains(&format!("https://github.com/someone/lab/releases/download/v0.3.0-lab.1/{asset}")), "{asked}");
    // a fork's published script differs from the source one only in the default_repo line (what release.yml does with sed)
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh")).unwrap();
    let forked: String = src.lines().map(|l| if l.starts_with("default_repo=") { "default_repo=\"someone/lab\"".to_string() } else { l.to_string() }).collect::<Vec<_>>().join("\n") + "\n";
    let p = fx.dir.join("forked.sh");
    std::fs::write(&p, forked).unwrap();
    let _ = std::fs::remove_file(fx.dir.join("curl_args.txt"));
    let bin = fake_curl(&fx);
    Command::new("sh").arg(&p).env_clear().env("HOME", &fx.home).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
    assert!(std::fs::read_to_string(fx.dir.join("curl_args.txt")).unwrap().contains("https://github.com/someone/lab/releases/latest/download/"));
    assert_eq!(src.matches("DanielChahine004").count(), 1, "the repository name appears once in install.sh, on the line release.yml rewrites");
    // bad values are refused before any download
    for bad in [&["--repo", "nope"][..], &["--repo", "a/b/c"], &["--version", "v1;rm"], &["--version"]] {
        let _ = std::fs::remove_file(fx.dir.join("curl_args.txt"));
        let (o, asked) = sh_with(&fx, bad);
        assert!(!o.status.success() && asked.is_empty() && text(&o.stderr).contains("install.sh:"), "{bad:?}: {}", text(&o.stderr));
    }
}

/// The planner reads the config file, not the shell `job install` ran in: a host reserve given to install is written there,
/// so the slice's quota and the threads jobs are sized from stay one figure.
#[cfg(target_os = "linux")]
#[test]
fn the_host_reserve_the_slice_was_sized_with_is_written_to_the_config() {
    let fx = Fx::new("reserve-kept");
    let o = fx.cmd(&["install", "--yes", "--dry-run", "--kind", "systemd"]).env("JOB_HOST_RESERVE", "7").env("JOBRS_TEST_NCPU", "16").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let slice = std::fs::read_to_string(fx.home.join(".config/systemd/user/jobs.slice")).unwrap();
    assert!(slice.contains("\nCPUQuota=900%\n"), "{slice}");
    let cfg = std::fs::read_to_string(fx.config()).unwrap();
    assert!(cfg.contains("\nhost_reserve_threads = 7\n"), "{cfg}");
}
