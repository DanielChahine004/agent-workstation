//! `job` started without XDG_RUNTIME_DIR (a plain shell or a hook): a fake `systemctl` on PATH records the two variables it
//! was given and fails, so each test reads both what was passed and what the error says.
#![cfg(target_os = "linux")] // the user bus is systemd's

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;

struct Fx {
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("userbus").join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        for d in ["bin", "state", "base"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let fake = dir.join("bin/systemctl");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"${{XDG_RUNTIME_DIR-unset}} ${{DBUS_SESSION_BUS_ADDRESS-unset}}\" >> {}\necho no-answer >&2\nexit 1\n", dir.join("seen").display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fx { dir }
    }

    fn uid(&self) -> u32 {
        std::fs::metadata(&self.dir).unwrap().uid()
    }

    /// `base/<uid>`, the stand-in for `/run/user/<uid>`.
    fn runtime(&self) -> PathBuf {
        self.dir.join("base").join(self.uid().to_string())
    }

    /// Run `job ls`; returns (stderr, the lines the fake systemctl wrote).
    fn ls(&self, set: &[(&str, &str)]) -> (String, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        c.arg("ls")
            .env_clear()
            .env("PATH", self.dir.join("bin"))
            .env("HOME", &self.dir)
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOBRS_TEST_RUNTIME_BASE", self.dir.join("base"));
        c.envs(set.iter().copied());
        let o = c.output().expect("run job");
        let seen = std::fs::read_to_string(self.dir.join("seen")).unwrap_or_default(); // no file: systemctl was not called, which the asserts report
        (String::from_utf8_lossy(&o.stderr).into_owned(), seen)
    }
}

fn booted() -> bool {
    let b = std::path::Path::new("/run/systemd/system").is_dir();
    if !b {
        eprintln!("skipped: this machine did not boot with systemd, so job calls no systemctl");
    }
    b
}

#[test]
fn an_unset_or_empty_runtime_dir_is_filled_from_the_owned_folder_and_logged_once() {
    if !booted() {
        return;
    }
    for (name, set) in [("unset", vec![]), ("empty", vec![("XDG_RUNTIME_DIR", "")])] {
        let fx = Fx::new(name);
        std::fs::create_dir(fx.runtime()).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(fx.runtime().join("bus")).unwrap();
        let (err, seen) = fx.ls(&set);
        let r = fx.runtime().display().to_string();
        assert_eq!(seen.lines().next(), Some(format!("{r} unix:path={r}/bus").as_str()), "{err}");
        assert_eq!(err.matches("job: fallback #").count(), 1, "{err}");
        assert!(err.contains(&format!("using XDG_RUNTIME_DIR={r}")), "{err}");
    }
}

#[test]
fn no_bus_socket_sets_no_bus_address_and_a_set_address_stays() {
    if !booted() {
        return;
    }
    let fx = Fx::new("nosocket");
    std::fs::create_dir(fx.runtime()).unwrap();
    let (err, seen) = fx.ls(&[]);
    assert_eq!(seen.lines().next(), Some(format!("{} unset", fx.runtime().display()).as_str()), "{err}");

    let fx = Fx::new("busset");
    std::fs::create_dir(fx.runtime()).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(fx.runtime().join("bus")).unwrap();
    let (err, seen) = fx.ls(&[("DBUS_SESSION_BUS_ADDRESS", "unix:path=/mine")]);
    assert_eq!(seen.lines().next(), Some(format!("{} unix:path=/mine", fx.runtime().display()).as_str()), "{err}");
}

#[test]
fn a_missing_folder_is_named_with_its_fix_and_posix_is_not_advised() {
    if !booted() {
        return;
    }
    let fx = Fx::new("missing");
    let (err, seen) = fx.ls(&[]);
    let r = fx.runtime().display().to_string();
    assert_eq!(seen.lines().next(), Some("unset unset"), "{err}");
    assert!(err.contains(&format!("{r} does not exist")), "{err}");
    assert!(err.contains(&format!("export XDG_RUNTIME_DIR={r}")) && err.contains("enable-linger"), "{err}");
    assert!(!err.contains("JOB_BACKEND"), "{err}");
}

#[test]
fn a_set_runtime_dir_stays_untouched() {
    if !booted() {
        return;
    }
    let fx = Fx::new("set");
    std::fs::create_dir(fx.runtime()).unwrap();
    let (err, seen) = fx.ls(&[("XDG_RUNTIME_DIR", "/elsewhere")]);
    assert_eq!(seen.lines().next(), Some("/elsewhere unset"), "{err}");
    assert!(!err.contains("job: fallback #"), "{err}");
    assert!(err.contains("JOB_BACKEND=posix"), "the advice for another cause is unchanged: {err}");
}
