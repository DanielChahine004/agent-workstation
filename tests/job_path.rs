//! `job run` refuses a program that is not on the job's PATH, before anything is registered. `--hold` keeps the runs from starting.
//! Expected values: what bash, `env` and the file system say about each made-up command, never the check's own output.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fx {
    dir: PathBuf,
    state: PathBuf,
    work: PathBuf,
    bin: PathBuf,
}

fn script(p: &std::path::Path, text: &str, mode: u32) {
    std::fs::write(p, text).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("job_path").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (state, work, bin) = (dir.join("state"), dir.join("work"), dir.join("bin"));
        for d in [&state, &work, &bin] {
            std::fs::create_dir_all(d).unwrap();
        }
        script(&bin.join("mytool"), "#!/bin/sh\n", 0o755);
        Fx { dir, state, work, bin }
    }

    /// `job run --hold ... -- CMD`, with PATH = the fixture's bin folder, the system folders, then `extra`.
    fn run(&self, extra_path: &[&str], opts: &[&str], cmd: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        for (k, _) in std::env::vars() {
            if k.starts_with("JOB_") || k.starts_with("JOBS_") || k == "CLAUDE_CODE_SESSION_ID" {
                c.env_remove(k);
            }
        }
        let mut path = vec![self.bin.display().to_string(), "/usr/bin".into(), "/bin".into()];
        path.extend(extra_path.iter().map(|s| s.to_string()));
        c.args(["run", "--hold", "--why", "path check test", "--step", "none", "--eta", "1m", "--mem", "1G", "--out", "o", "--disk", "1K"])
            .args(opts)
            .arg("--")
            .args(cmd)
            .current_dir(&self.work)
            .env("PATH", path.join(":"))
            .env("HOME", &self.dir)
            .env("JOBS_STATE", &self.state)
            .env("JOB_BACKEND", "posix")
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "job-path-test");
        c.output().expect("run job")
    }

    fn accepted(&self, cmd: &[&str]) {
        let o = self.run(&[], &[], cmd);
        assert!(o.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// The refusal text; nothing may be registered.
    fn refused(&self, extra_path: &[&str], cmd: &[&str]) -> String {
        let before = self.records();
        let o = self.run(extra_path, &[], cmd);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success(), "{cmd:?} was accepted: {}", String::from_utf8_lossy(&o.stdout));
        assert_eq!(self.records(), before, "{cmd:?}: a refused run leaves no record");
        err
    }

    fn records(&self) -> usize {
        std::fs::read_dir(self.state.join("jobs")).map(|r| r.filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "json")).count()).unwrap_or(0)
    }
}

#[test]
fn a_missing_program_is_refused_naming_the_first_three_path_entries() {
    let fx = Fx::new("missing");
    let e = fx.refused(&["/opt/fourth"], &["nosuchprog", "build"]);
    let want = format!("nosuchprog not found on the job's PATH (PATH={}/.pixi/bin:{}/.local/bin:{}, first 3 entries)", fx.dir.display(), fx.dir.display(), fx.bin.display());
    assert!(e.contains(&want), "{e}\nwant: {want}");
}

#[test]
fn wrappers_and_assignments_are_looked_through() {
    let fx = Fx::new("wrap");
    for cmd in [
        &["env", "A=1", "nosuchprog"][..],
        &["env", "-u", "HOME", "nosuchprog"],
        &["nice", "-n", "5", "nosuchprog"],
        &["time", "-p", "nosuchprog"],
        &["env", "nice", "nosuchprog"],
        &["A=1 nosuchprog x"],
        &["A='two words' nice -n5 nosuchprog x && echo done"],
    ] {
        let e = fx.refused(&[], cmd);
        assert!(e.contains("nosuchprog not found on the job's PATH"), "{cmd:?}: {e}");
    }
    // env runs programs, not shell builtins
    let e = fx.refused(&[], &["env", "shopt"]);
    assert!(e.contains("shopt not found"), "{e}");
}

#[test]
fn what_the_shell_can_run_is_accepted() {
    let fx = Fx::new("ok");
    let tools = fx.dir.join("more");
    std::fs::create_dir_all(&tools).unwrap();
    script(&tools.join("othertool"), "#!/bin/sh\n", 0o755);
    script(&fx.work.join("run.sh"), "#!/bin/sh\n", 0o755);
    let own_path = format!("PATH={}:$PATH othertool", tools.display());
    let env_path = format!("PATH={}", tools.display());
    for cmd in [
        &["mytool", "--x"][..],
        &["cd /tmp && nosuchprog-after-cd"],
        &["export A=1; mytool"],
        &["for i in 1 2; do echo $i; done"],
        &["( mytool )"],
        &["$TOOL --x"],
        &["~/nowhere-$X/prog"],
        &["./run.sh"],
        &["env", "A=1", "mytool"],
        &["nice", "mytool"],
        &["time", "mytool"],
        &["env", &env_path, "othertool"],
        &[own_path.as_str()],
    ] {
        fx.accepted(cmd);
    }
}

#[test]
fn a_program_given_by_path_must_exist_and_be_executable() {
    let fx = Fx::new("path");
    script(&fx.work.join("plain.sh"), "#!/bin/sh\n", 0o644);
    let e = fx.refused(&[], &["/no/such/prog"]);
    assert!(e.contains("/no/such/prog not found on the job's PATH") || e.contains("/no/such/prog: no such file"), "{e}");
    let e = fx.refused(&[], &["./plain.sh", "1"]);
    assert!(e.contains("./plain.sh: not executable"), "{e}");
}

#[test]
fn a_run_after_another_may_name_a_program_that_is_not_built_yet() {
    let fx = Fx::new("after");
    let o = fx.run(&[], &[], &["mytool"]);
    let first = String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap().to_string();
    let o = fx.run(&[], &["--after", &first], &["./built-by-the-first"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = fx.run(&[], &["--after", &first], &["nosuchprog"]);
    assert!(!o.status.success(), "a bare name is still checked");
}

/// The unquoted `env PATH=$PATH prog` of a shell whose PATH holds a folder with a space: the words split, and `env` takes
/// the second half of the folder for the program.
#[test]
fn a_path_entry_with_a_space_that_splits_env_is_named() {
    let fx = Fx::new("space");
    let entry = "/mnt/c/Program Files/Quarto/bin";
    let split = format!("PATH={}:/mnt/c/Program", fx.bin.display());
    let e = fx.refused(&[entry], &["env", &split, "Files/Quarto/bin", "mytool"]);
    assert!(e.contains(&format!("the PATH entry \"{entry}\" has a space")), "{e}");
    // the same inside one shell text, where the job's own shell would do the splitting
    let e = fx.refused(&[entry], &["env PATH=$PATH mytool"]);
    assert!(e.contains(&format!("the PATH entry \"{entry}\" has a space")), "{e}");
    fx.run(&[entry], &[], &["env PATH=\"$PATH\" mytool"]).status.success().then_some(()).expect("a quoted $PATH does not split");
}

/// A made-up `pixi`: its environment `default` is the folder `envbin`, its one task is `mytask`.
#[test]
fn pixi_run_is_checked_in_the_environment_pixi_reports() {
    let fx = Fx::new("pixi");
    let envbin = fx.dir.join("envbin");
    std::fs::create_dir_all(&envbin).unwrap();
    script(&envbin.join("in-env"), "#!/bin/sh\n", 0o755);
    let fake = format!(
        "#!/bin/sh\ncase \"$1\" in\n  shell-hook) echo '{{\"environment_variables\":{{\"PATH\":\"{}:/usr/bin\"}}}}';;\n  task) echo '[{{\"features\":[{{\"tasks\":[{{\"name\":\"mytask\"}}]}}]}}]';;\nesac\n",
        envbin.display()
    );
    script(&fx.bin.join("pixi"), &fake, 0o755);
    fx.accepted(&["pixi", "run", "in-env"]);
    fx.accepted(&["pixi", "run", "-e", "default", "mytask"]);
    fx.accepted(&["pixi run --locked bash -c 'x'"]);
    let e = fx.refused(&[], &["pixi", "run", "--manifest-path", "p.toml", "nosuchprog"]);
    assert!(e.contains("nosuchprog not found on the job's PATH (PATH="), "{e}");
    let e = fx.refused(&[], &["env", "A=1", "pixi", "run", "--frozen", "nosuchprog"]);
    assert!(e.contains("nosuchprog not found"), "{e}");
}
