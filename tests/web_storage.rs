//! End to end: the storage routes of `job serve` (stage 5, part G) on an ephemeral port, a scratch state folder and scratch code
//! folders. A test server (`JOBRS_TEST_UNITS=1`) starts no scan loop, so nothing here measures a real disk or runs a Windows Python.

mod common;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    port: u16,
    _dir: common::Tmp,
}

impl Server {
    fn start(name: &str) -> (Server, PathBuf) {
        let dir = common::tmp(format!("web-storage/{name}"));
        for d in ["state/jobs", "state/logs", "state/env", "state/progress", "Code/alpha", "Code/.hidden", "opt/geant4/install/lib/cmake/Geant4"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("Code/alpha/correspondence.md"), "x").unwrap();
        std::fs::write(dir.join("Code/alpha/CLAUDE.md"), "## Objective\nObjective: Fit it.\nMeasures: speed\n").unwrap();
        std::fs::write(dir.join("opt/geant4/install/lib/cmake/Geant4/Geant4ConfigVersion.cmake"), "set(PACKAGE_VERSION \"11.4.3\")\n").unwrap();
        // what the Python server would have written
        std::fs::write(dir.join("state/du.json"), r#"{"t": 1.0, "took": 90, "entries": [["/", 1000]], "unreadable": 3}"#).unwrap();
        let env = [
            ("JOBS_STATE", dir.join("state").display().to_string()),
            ("JOB_CONFIG", dir.join("config.toml").display().to_string()),
            ("JOBRS_TEST_UNITS", "1".into()),
            ("JOB_BACKUPS", dir.join("backups").display().to_string()),
            ("JOB_PROJECT_ROOTS", dir.join("Code").display().to_string()),
            ("JOBS_OPT", dir.join("opt").display().to_string()),
            ("JOBS_WIN_CODE", dir.join("wincode").display().to_string()),
            ("JOB_WIN_PYTHON", "/nonexistent/python.exe".into()),
        ];
        let mut child = common::job(&dir).args(["serve", "--port", "0"]).envs(env).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765);
        let path = dir.to_path_buf();
        (Server { child, port, _dir: dir }, path)
    }

    fn call(&self, method: &str, path: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: 0\r\n\r\n", self.port);
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_storage_routes_and_the_disks_block() {
    if common::skip_without_systemd("the_storage_routes_and_the_disks_block") {
        return;
    }
    let (srv, dir) = Server::start("routes");

    // /api/status: the disks block holds the volumes, the WSL disk, the du breakdown Python wrote, and no Windows scans
    let (code, body) = srv.call("GET", "/api/status");
    assert_eq!(code, 200, "{body}");
    let st: Value = serde_json::from_str(&body).unwrap();
    let disks = &st["machine"]["disks"];
    assert!(disks["wsl"]["total"].as_u64().unwrap() > 0 && disks["wsl"]["used"].as_u64().unwrap() > 0);
    assert!(disks["volumes"].is_array());
    assert_eq!(disks["breakdown"]["took"], 90);
    assert_eq!(disks["breakdown"]["unreadable"], 3);
    assert_eq!(disks["scans"], serde_json::json!({}));
    assert!(st["gpu_users"].is_array());

    // /api/workspaces: empty roots until the first scan ends, then the folders with sizes, facts, pins and objectives
    let t0 = Instant::now();
    let v: Value = loop {
        let (code, body) = srv.call("GET", "/api/workspaces");
        assert_eq!(code, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        if !v["t"].is_null() && !v["sized_t"].is_null() {
            break v;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "the workspaces scan never ended: {v}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let roots = v["roots"].as_array().unwrap();
    assert_eq!(roots.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["wsl-code", "win-code", "opt"]);
    let alpha = &roots[0]["items"][0];
    assert_eq!((alpha["name"].as_str(), alpha["kind"].as_str(), alpha["corr"].as_bool(), alpha["md"].as_bool()), (Some("alpha"), Some("folder"), Some(true), Some(true)));
    assert!(alpha["size"].as_u64().unwrap() > 0, "{alpha}");
    assert_eq!(alpha["note"], "");
    assert!(roots[0]["size"].as_u64().unwrap() >= alpha["size"].as_u64().unwrap());
    assert!(roots[1]["items"].as_array().unwrap().is_empty() && roots[1]["size"].is_null()); // the Windows folder does not exist
    let g4 = &roots[2]["items"][0];
    assert_eq!((g4["name"].as_str(), g4["kind"].as_str()), (Some("geant4"), Some("build")));
    assert_eq!(g4["build"]["version"], "11.4.3");
    assert_eq!(g4["build"]["how"], "cmake install");
    assert_eq!(g4["pins"], serde_json::json!([{"package": "geant4", "version": "11.4.3", "env": "install"}]));

    // /api/disk-tree: a drive that was never measured, and names that are no drive
    for q in ["d=Z:", "d=nope"] {
        let (code, body) = srv.call("GET", &format!("/api/disk-tree?{q}"));
        assert_eq!((code, body.as_str()), (404, "not measured yet"), "{q}");
    }
    for q in ["d=", ""] {
        let (code, body) = srv.call("GET", &format!("/api/disk-tree?{q}"));
        assert_eq!((code, body.as_str()), (400, "send d, a drive: none has been measured yet"), "{q}");
    }
    // a scan file Python wrote is served, the system folders marked
    std::fs::write(dir.join("state/windu-Y.json"), r#"{"t": 5.0, "took": 1.0, "tree": {"n": "Y:", "s": 10, "c": [{"n": "Windows", "s": 4}]}}"#).unwrap();
    let (code, body) = srv.call("GET", "/api/disk-tree?d=y:");
    assert_eq!(code, 200, "{body}");
    let tree: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(tree["tree"]["c"][0]["k"], "win");
    let t1 = Instant::now();
    let scan = loop {
        // the sampler looks again within a second while a page is open
        let st: Value = serde_json::from_str(&srv.call("GET", "/api/status").1).unwrap();
        let scan = st["machine"]["disks"]["scans"]["Y:"].clone();
        if !scan.is_null() || t1.elapsed() > Duration::from_secs(20) {
            break scan;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(scan, serde_json::json!({"t": 5.0, "took": 1.0, "cpu": null, "unreadable": null}));

    // /api/du/rescan: a drive that is not mounted; the page's header is required
    assert_eq!(srv.call("POST", "/api/du/rescan?d=Q:"), (404, "no such drive".to_string()));
    let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.write_all(format!("POST /api/du/rescan HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n\r\n", srv.port).as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 403"), "{raw}");
}
