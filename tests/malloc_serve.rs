//! `job serve` (the real binary) fixes glibc's two allocator thresholds at its start. A preloaded `mallopt` records each call
//! the server makes, passes it on, or refuses it. The parameter numbers are those of glibc's <malloc.h>.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

mod common;

use std::path::Path;
use std::process::Command;

const M_TRIM_THRESHOLD: i32 = -1;
const M_MMAP_THRESHOLD: i32 = -3;

const SHIM: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int mallopt(int param, int value) {
    int (*real)(int, int) = (int (*)(int, int))dlsym(RTLD_NEXT, "mallopt");
    int rc = getenv("SHIM_REFUSE") ? 0 : real(param, value);
    int fd = open(getenv("SHIM_LOG"), O_WRONLY | O_APPEND | O_CREAT, 0600);
    if (fd < 0) abort();
    dprintf(fd, "%d %d %d %d\n", (int)getpid(), param, value, rc);
    close(fd);
    return rc;
}
"#;

/// One server start that ends at once: its port is taken. Returns the server's own `(param, value, result)` calls and its stderr.
fn start(name: &str, env: &[(&str, &str)]) -> (Vec<(i32, i32, i32)>, String) {
    let dir = common::tmp(format!("malloc_serve/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(dir.join("shim.c"), SHIM).unwrap();
    let so = dir.join("shim.so");
    let cc = Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&so).arg(dir.join("shim.c")).arg("-ldl").status().expect("cc");
    assert!(cc.success(), "cc could not build the shim");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let log = dir.join("calls");
    let mut c = common::job(&dir);
    for k in ["MALLOC_MMAP_THRESHOLD_", "MALLOC_TRIM_THRESHOLD_", "GLIBC_TUNABLES"] {
        c.env_remove(k);
    }
    let child = c
        .args(["serve", "--port", &taken.local_addr().unwrap().port().to_string()])
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_CONFIG", dir.join("config.toml"))
        .env("JOBRS_TEST_UNITS", "1")
        .env("LD_PRELOAD", &so)
        .env("SHIM_LOG", &log)
        .envs(env.iter().copied())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start job serve");
    let pid = child.id().to_string();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("cannot listen"), "the server ended for another reason: {err}");
    (calls(&log, &pid), err)
}

fn calls(log: &Path, pid: &str) -> Vec<(i32, i32, i32)> {
    let text = match std::fs::read_to_string(log) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => panic!("{}: {e}", log.display()),
    };
    text.lines()
        .filter_map(|l| l.strip_prefix(pid)?.strip_prefix(' '))
        .map(|l| {
            let v: Vec<i32> = l.split(' ').map(|w| w.parse().expect("a number")).collect();
            (v[0], v[1], v[2])
        })
        .filter(|c| c.0 == M_MMAP_THRESHOLD || c.0 == M_TRIM_THRESHOLD)
        .collect()
}

#[test]
fn serve_sets_both_thresholds_to_1_mb_at_its_start() {
    let (calls, err) = start("both", &[]);
    assert_eq!(calls, [(M_MMAP_THRESHOLD, 1 << 20, 1), (M_TRIM_THRESHOLD, 1 << 20, 1)]);
    assert!(!err.contains("allocator thresholds"), "{err}");
}

#[test]
fn serve_leaves_alone_what_the_environment_sets() {
    let (c, _) = start("env-mmap", &[("MALLOC_MMAP_THRESHOLD_", "131072")]);
    assert_eq!(c, [(M_TRIM_THRESHOLD, 1 << 20, 1)]);
    let (c, _) = start("env-trim", &[("MALLOC_TRIM_THRESHOLD_", "131072")]);
    assert_eq!(c, [(M_MMAP_THRESHOLD, 1 << 20, 1)]);
    let (c, _) = start("tunables", &[("GLIBC_TUNABLES", "glibc.malloc.mmap_threshold=131072:glibc.malloc.trim_threshold=131072")]);
    assert_eq!(c, []);
}

#[test]
fn a_refused_threshold_is_a_named_counted_fallback_and_the_server_goes_on() {
    let (calls, err) = start("refused", &[("SHIM_REFUSE", "1")]);
    assert_eq!(calls, [(M_MMAP_THRESHOLD, 1 << 20, 0), (M_TRIM_THRESHOLD, 1 << 20, 0)]);
    for (n, name) in [(1, "M_MMAP_THRESHOLD"), (2, "M_TRIM_THRESHOLD")] {
        let line = format!("job: fallback #{n} (allocator thresholds): mallopt({name}) was refused; using glibc's own moving threshold");
        assert!(err.contains(&line), "no line {line:?} in: {err}");
    }
}
