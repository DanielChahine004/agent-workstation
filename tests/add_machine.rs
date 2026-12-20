//! `POST /api/setup/machine` end to end: `job serve` on an ephemeral port with stand-in `ssh`, `ssh-copy-id` and `ssh-keygen` first on PATH
//! (no real machine is contacted), a scratch HOME, config and machines file. The password must appear in no file, log or program argument.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PW: &str = "s3cret-Pw-7431";

const KEYGEN: &str = r#"#!/bin/bash
echo "ssh-keygen $*" >> "$STANDIN/argv.log"
while [ $# -gt 0 ]; do [ "$1" = -f ] && f="$2"; shift; done
echo PRIVATE > "$f"; echo "ssh-ed25519 AAAA test" > "$f.pub"
"#;
// the helper named by SSH_ASKPASS must print the password; the stand-in checks it and records only whether it matched
const COPYID: &str = r#"#!/bin/bash
echo "ssh-copy-id $*" >> "$STANDIN/argv.log"
echo "askpass-file: $(cat "$SSH_ASKPASS")" >> "$STANDIN/askpass.log"
echo "force=$SSH_ASKPASS_REQUIRE display=${DISPLAY:+set}" >> "$STANDIN/askpass.log"
got="$("$SSH_ASKPASS")"
if [ "$got" != "$WANT_PW" ]; then echo "Permission denied (publickey,password)." >&2; exit 1; fi
touch "$STANDIN/authorized"
"#;
const SSH: &str = r#"#!/bin/bash
echo "ssh $*" >> "$STANDIN/argv.log"
[ -e "$STANDIN/authorized" ] || { echo "user@host: Permission denied (publickey)." >&2; exit 255; }
exit 0
"#;

struct Fx {
    server: Child,
    port: u16,
    dir: PathBuf,
    stderr: PathBuf,
}

impl Fx {
    fn new(name: &str, extra_config: &str, machines: Option<&str>) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("add_machine").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let (bin, home, standin) = (dir.join("bin"), dir.join("home"), dir.join("standin"));
        for d in [&bin, &home, &standin, &dir.join("state")] {
            std::fs::create_dir_all(d).unwrap();
        }
        for (n, body) in [("ssh-keygen", KEYGEN), ("ssh-copy-id", COPYID), ("ssh", SSH)] {
            std::fs::write(bin.join(n), body).unwrap();
            std::fs::set_permissions(bin.join(n), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, extra_config).unwrap();
        let mf = dir.join("machines.toml");
        if let Some(m) = machines {
            std::fs::write(&mf, m).unwrap();
        }
        let stderr = dir.join("server.stderr");
        let mut server = Command::new(env!("CARGO_BIN_EXE_job"))
            .args(["serve", "--port", "0"])
            .env_clear()
            .envs([
                ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
                ("HOME", home.display().to_string()),
                ("JOBS_STATE", dir.join("state").display().to_string()),
                ("JOB_CONFIG", cfg.display().to_string()),
                ("JOB_MACHINES", mf.display().to_string()),
                ("JOBRS_TEST_UNITS", "1".into()),
                ("JOB_BACKUPS", dir.join("backups").display().to_string()),
                ("STANDIN", standin.display().to_string()),
                ("WANT_PW", PW.into()),
            ])
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).unwrap();
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765);
        Fx { server, port, dir, stderr }
    }

    fn req(&self, method: &str, path: &str, body: &str, headers: &[(&str, &str)]) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut r = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n", self.port);
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        r += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
        s.write_all(r.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let t = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = t.split_once("\r\n\r\n").expect("a response");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    fn add(&self, host: &str, user: &str, pw: &str) -> (u16, String) {
        let body = serde_json::json!({"host": host, "user": user, "password": pw}).to_string();
        self.req("POST", "/api/setup/machine", &body, &[("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json")])
    }

    fn get(&self, path: &str) -> Value {
        let (c, b) = self.req("GET", path, "", &[]);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap_or_default()
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn files_under(d: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(d).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() { files_under(&p, out) } else { out.push(p) }
    }
}

#[test]
fn adding_a_machine_sets_up_the_key_the_lists_and_the_map_without_a_restart_and_never_keeps_the_password() {
    let fx = Fx::new("ok", "# my config\nport = 9\ncluster_label = \"LAB\"\n", Some("# mine\n[node-a]\nssh = \"node-a\"\nroot = \"~/w\"\n"));
    assert_eq!(fx.get("/api/cluster/nodes")["cluster_nodes"], serde_json::json!([]));
    std::fs::write(fx.dir.join("state/cluster_nodes.json"), r#"{"t": 1}"#).unwrap(); // the sampler's file, which the route serves once a node is listed
    let (c, b) = fx.add("macbook-air.local", "me", PW);
    assert_eq!(c, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((v["name"].as_str(), v["message"].as_str()), (Some("macbook-air"), Some("Added macbook-air; it shows on the Map.")));
    // the key was made, the alias written, the machine listed, config.toml edited with its comment kept
    assert!(fx.dir.join("home/.ssh/id_ed25519.pub").exists());
    assert_eq!(fx.read("home/.ssh/config"), "Host macbook-air\n  HostName macbook-air.local\n  User me\n");
    let m = fx.read("machines.toml");
    assert!(m.starts_with("# mine\n[node-a]") && m.ends_with("[macbook-air]\nssh = \"macbook-air\"\nroot = \"~/workstation\"\n"), "{m}");
    let c = fx.read("config.toml");
    assert!(c.starts_with("# my config\nport = 9\n") && c.contains("cluster_label = \"LAB\"") && c.contains("cluster_nodes = [\"macbook-air\"]"), "{c}");
    // live: the running server's Map list has the node with no restart
    assert_eq!(fx.get("/api/cluster/nodes")["cluster_nodes"], serde_json::json!(["macbook-air"]));
    // GET /api/setup lists the machines; each is checked in a thread, so poll until reachable
    let t0 = Instant::now();
    let states = loop {
        let s = fx.get("/api/setup");
        let ms: Vec<(String, String)> = s["machines"].as_array().unwrap().iter().map(|m| (m["name"].as_str().unwrap().into(), m["state"].as_str().unwrap().into())).collect();
        if ms.iter().all(|(_, st)| st == "reachable") || t0.elapsed() > Duration::from_secs(20) {
            break ms;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(states, [("node-a".to_string(), "reachable".to_string()), ("macbook-air".to_string(), "reachable".to_string())]);
    // the password: not in argv of any stand-in call, not in the askpass helper, not in any file or the server's log
    let argv = fx.read("standin/argv.log");
    assert!(argv.contains("ssh-copy-id -i ") && argv.contains("me@macbook-air.local") && argv.contains("ssh -o BatchMode=yes"), "{argv}");
    let ask = fx.read("standin/askpass.log");
    assert!(ask.contains("force=force display=set") && ask.contains("JOB_ADD_MACHINE_PW"), "{ask}");
    let mut all = Vec::new();
    files_under(&fx.dir, &mut all);
    for f in all {
        if f.starts_with(fx.dir.join("bin")) {
            continue; // the stand-ins hold the wanted password's name, not its value
        }
        let bytes = std::fs::read(&f).unwrap();
        assert!(!bytes.windows(PW.len()).any(|w| w == PW.as_bytes()), "the password is in {}", f.display());
    }
    assert!(!std::fs::read_to_string(&fx.stderr).unwrap().contains(PW));
    assert!(!fx.dir.join("state").read_dir().unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("askpass")), "the helper folder is removed");
    // a second add of the same machine is refused
    let (c, b) = fx.add("macbook-air", "me", PW);
    assert_eq!(c, 409, "{b}");
    assert!(b.contains("already listed"), "{b}");
}

#[test]
fn a_wrong_password_a_bad_address_and_a_refused_request_each_fail_loudly_and_change_nothing() {
    let fx = Fx::new("refuse", "", None);
    let (c, b) = fx.add("box", "me", "wrong");
    assert_eq!(c, 502, "{b}");
    assert!(b.contains("could not copy the key to me@box") && b.contains("Permission denied"), "{b}");
    for (h, u, p) in [("-oProxyCommand=x", "me", PW), ("a b", "me", PW), ("box", "-x", PW), ("box", "m'e", PW), ("box", "me", "")] {
        let (c, b) = fx.add(h, u, p);
        assert_eq!(c, 400, "{h} {u}: {b}");
    }
    for f in ["machines.toml", "home/.ssh/config"] {
        assert!(!fx.dir.join(f).exists(), "{f} was written");
    }
    assert_eq!(fx.read("config.toml"), "");
    assert_eq!(fx.get("/api/cluster/nodes")["cluster_nodes"], serde_json::json!([]));
    assert!(!fx.dir.join("standin/argv.log").exists() || !fx.read("standin/argv.log").contains("BatchMode") , "no login check ran for a refused password");
    // the page rules: no custom header, a foreign Origin, a wrong Host, a body that is not exactly the three fields
    let body = r#"{"host":"box","user":"me","password":"x"}"#;
    assert_eq!(fx.req("POST", "/api/setup/machine", body, &[]).0, 403);
    assert_eq!(fx.req("POST", "/api/setup/machine", body, &[("X-Requested-By", "jobs-dashboard"), ("Origin", "https://evil.example")]).0, 403);
    let h = [("X-Requested-By", "jobs-dashboard")];
    assert_eq!(fx.req("POST", "/api/setup/machine", r#"{"host":"box","user":"me","password":"x","extra":1}"#, &h).0, 400);
    assert_eq!(fx.req("POST", "/api/setup/machine", "nope", &h).0, 400);
}

#[test]
fn a_name_the_ssh_config_already_has_is_refused_before_anything_is_changed() {
    let fx = Fx::new("sshdup", "", None);
    std::fs::create_dir_all(fx.dir.join("home/.ssh")).unwrap();
    std::fs::write(fx.dir.join("home/.ssh/config"), "Host box\n  HostName other\n").unwrap();
    let (c, b) = fx.add("box.lan", "me", PW);
    assert_eq!(c, 409, "{b}");
    assert!(b.contains("already has a Host box"), "{b}");
    assert!(!fx.dir.join("standin/argv.log").exists(), "the machine was not contacted");
}
