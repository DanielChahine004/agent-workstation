//! The push add-on's own state folder: `vapid.json` (the server's key pair), `subs.json` (the subscriptions) and `config.json`
//! (`sub`, the VAPID contact URL). Python: `PushStore` and `check_subscription` in job.py. The files are mode 600, the folder 700,
//! and a write is atomic. This code never writes to Python's `state/webpush/`: `init --from DIR` only reads it.

use super::crypto::{self, Vapid};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const KINDS: [&str; 11] = ["finished", "needs_you", "job", "idle", "collision", "pr", "question", "project", "sched", "waiting", "upstream"];

pub struct Store {
    pub dir: PathBuf,
    subs: Mutex<Vec<Value>>,
    /// Disk -> the `warned_at` of the low-disk notice last pushed for it (`disk_sent.json`), so a restart repeats none. The VPN
    /// notices keep their marks here too, as `vpn-warn` and `vpn-drop`, and the waiting items' as `wait:<key>` (no disk has such a name).
    disk_sent: Mutex<BTreeMap<String, f64>>,
}

fn write_atomic(path: &Path, body: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    f.write_all(body.as_bytes()).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

fn read_json(path: &Path) -> Result<Value, String> {
    let t = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&t).map_err(|e| format!("{} is not JSON: {e}", path.display()))
}

fn mkdir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("cannot restrict {}: {e}", dir.display()))
}

/// Make the state folder of a new install: the key pair (copied from Python's folder `from`, read only, or newly made when `from` is
/// None), the contact URL and an empty subscription list (copied from `from` when it has one).
pub fn init(dir: &Path, from: Option<&Path>, sub: &str) -> Result<String, String> {
    if !sub.starts_with("https://") {
        return Err(format!("--sub must be the dashboard's https URL (the VAPID contact, never an e-mail address), got {sub:?}"));
    }
    mkdir(dir)?;
    if dir.join("vapid.json").exists() {
        return Err(format!("{} already exists: this install is done (remove the folder to start again)", dir.join("vapid.json").display()));
    }
    let (vapid, subs) = match from {
        Some(f) => {
            let v = read_json(&f.join("vapid.json"))?;
            Vapid::load(v["private"].as_str().ok_or("vapid.json has no `private`")?, v["public"].as_str().ok_or("vapid.json has no `public`")?)?;
            let s = match read_json(&f.join("subs.json")) {
                Ok(s) if s.is_array() => s,
                Ok(_) => return Err(format!("{} is not a list", f.join("subs.json").display())),
                Err(e) if !f.join("subs.json").exists() => {
                    eprintln!("push init: {e}; starting with no subscriptions");
                    json!([])
                }
                Err(e) => return Err(e),
            };
            (v, s)
        }
        None => {
            let (d, q) = Vapid::generate()?;
            (json!({"private": d, "public": q, "created": crate::core::when::now() as i64}), json!([]))
        }
    };
    write_atomic(&dir.join("vapid.json"), &serde_json::to_string_pretty(&vapid).expect("JSON serialises"))?;
    write_atomic(&dir.join("subs.json"), &serde_json::to_string_pretty(&subs).expect("JSON serialises"))?;
    write_atomic(&dir.join("config.json"), &json!({"sub": sub}).to_string())?;
    Ok(format!("push state in {}: {} subscription(s), key {}", dir.display(), subs.as_array().map_or(0, Vec::len), vapid["public"].as_str().unwrap_or("")))   // fallback: the key was loaded and checked just above; this is only the message
}

pub fn check_kinds(v: &Value) -> Result<Vec<String>, String> {
    let list = v.as_array().ok_or("bad kinds")?;
    let mut out: Vec<String> = vec![];
    for k in list {
        let k = k.as_str().ok_or("bad kinds")?;
        if k == "narrator" {
            continue; // a page opened before the narrator was removed may still send it (Python drops it too)
        }
        if !KINDS.contains(&k) {
            return Err("bad kinds".into());
        }
        if !out.iter().any(|x| x == k) {
            out.push(k.to_string());
        }
    }
    out.sort_by_key(|k| KINDS.iter().position(|x| x == k));
    Ok(out)
}

/// A PushSubscription from the browser: (endpoint, p256dh, auth) or the reason it is bad. `allow_local`: the test switch
/// (`JOB_PUSH_ALLOW_LOCAL=1`) that lets an `http://127.0.0.1` stand-in endpoint through.
pub fn check_subscription(sub: &Value, allow_local: bool) -> Result<(String, String, String), String> {
    let (Some(ep), Some(keys)) = (sub.get("endpoint").and_then(Value::as_str), sub.get("keys").and_then(Value::as_object)) else { return Err("bad subscription".into()) };
    let u = ureq::Agent::new().get(ep).request_url().map(|r| r.as_url().clone());
    let u = u.map_err(|_| "bad endpoint".to_string())?;
    let host = u.host_str().unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_lowercase();   // fallback: a URL with no host is refused as a bad endpoint just below
    // Python: a bare IP address (or any host of only 0-9a-f and `:` or `.`) is refused
    static NUMERIC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let numeric = NUMERIC.get_or_init(|| regex::Regex::new(r"^([0-9.]+|[0-9a-f:]+)$").expect("fixed pattern")).is_match(&host);
    let local_ok = allow_local && u.scheme() == "http" && host == "127.0.0.1";
    if !local_ok && (u.scheme() != "https" || host.is_empty() || host == "localhost" || numeric) || ep.len() > 1024 || !u.username().is_empty() || u.password().is_some() {
        return Err("bad endpoint".into());
    }
    let key = |k: &str| keys.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(|| "bad keys".to_string());
    let (p, a) = (key("p256dh")?, key("auth")?);
    match (crypto::unb64u(&p), crypto::unb64u(&a)) {
        (Ok(pb), Ok(ab)) if pb.len() == 65 && pb[0] == 4 && ab.len() == 16 => Ok((ep.to_string(), p, a)),
        _ => Err("bad keys".into()),
    }
}

impl Store {
    pub fn open(dir: &Path) -> Result<Store, String> {
        let subs = match read_json(&dir.join("subs.json"))? {
            Value::Array(a) => a,
            _ => return Err(format!("{} is not a list", dir.join("subs.json").display())),
        };
        for s in &subs {
            let ok = s.get("endpoint").and_then(Value::as_str).is_some() && s.get("keys").is_some_and(Value::is_object);
            if !ok {
                return Err(format!("{}: a subscription has no endpoint or keys: {s}", dir.join("subs.json").display()));
            }
        }
        let path = dir.join("disk_sent.json");
        let disk_sent = if path.exists() { serde_json::from_value(read_json(&path)?).map_err(|e| format!("{}: {e}", path.display()))? } else { BTreeMap::new() };
        Ok(Store { dir: dir.to_path_buf(), subs: Mutex::new(subs), disk_sent: Mutex::new(disk_sent) })
    }

    pub fn vapid(&self) -> Result<Vapid, String> {
        let v = read_json(&self.dir.join("vapid.json"))?;
        Vapid::load(v["private"].as_str().ok_or("vapid.json has no `private`")?, v["public"].as_str().ok_or("vapid.json has no `public`")?)
    }

    /// The VAPID contact URL of `config.json`.
    pub fn contact(&self) -> Result<String, String> {
        let c = read_json(&self.dir.join("config.json"))?;
        c["sub"].as_str().filter(|s| s.starts_with("https://")).map(str::to_string).ok_or_else(|| format!("{} has no https `sub`", self.dir.join("config.json").display()))
    }

    fn save(&self, subs: &[Value]) -> Result<(), String> {
        write_atomic(&self.dir.join("subs.json"), &serde_json::to_string_pretty(subs).expect("JSON serialises"))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Value>> {
        self.subs.lock().expect("subscription lock")
    }

    pub fn get(&self, endpoint: &str) -> Option<Value> {
        self.lock().iter().find(|s| s["endpoint"] == endpoint).cloned()
    }

    pub fn disk_sent(&self, disk: &str) -> Option<f64> {
        self.disk_sent.lock().expect("disk marks lock").get(disk).copied()
    }

    /// Kept in memory even when the file cannot be written, so this process still repeats nothing.
    pub fn mark_disk_sent(&self, disk: &str, warned_at: f64) -> Result<(), String> {
        let mut m = self.disk_sent.lock().expect("disk marks lock");
        m.insert(disk.to_string(), warned_at);
        // a waiting item's notice is offered for half an hour: its mark is not needed after a day
        m.retain(|k, t| !k.starts_with("wait:") || warned_at - *t <= 86400.0);
        write_atomic(&self.dir.join("disk_sent.json"), &serde_json::to_string(&*m).expect("JSON serialises"))
    }

    pub fn count(&self) -> usize {
        self.lock().len()
    }

    pub fn upsert(&self, endpoint: &str, p256dh: &str, auth: &str, label: &str, kinds: Option<Vec<String>>, old_endpoint: Option<&str>) -> Result<Value, String> {
        let mut subs = self.lock();
        let old = old_endpoint.filter(|o| *o != endpoint).and_then(|o| subs.iter().position(|s| s["endpoint"] == o));
        let mut idx = subs.iter().position(|s| s["endpoint"] == endpoint);
        if idx.is_none() {
            let mut s = json!({"endpoint": endpoint, "keys": {}, "created": crate::core::when::now() as i64, "label": "", "kinds": KINDS, "snooze_until": 0, "kinds_v": 8});
            if let Some(o) = old.map(|i| subs[i].clone()) {
                // the browser rotated its subscription: carry the settings over
                for k in ["label", "kinds", "snooze_until"] {
                    if let Some(v) = o.get(k) {
                        s[k] = v.clone();
                    }
                }
            }
            subs.push(s);
            idx = Some(subs.len() - 1);
        }
        let mut i = idx.expect("set above");
        if let Some(o) = old {
            subs.remove(o);
            if o < i {
                i -= 1;
            }
        }
        let s = &mut subs[i];
        s["keys"] = json!({"p256dh": p256dh, "auth": auth});
        if !label.is_empty() {
            s["label"] = json!(label);
        }
        if let Some(k) = kinds {
            s["kinds"] = json!(k);
        }
        let out = s.clone();
        self.save(&subs)?;
        Ok(out)
    }

    pub fn remove(&self, endpoint: &str) -> Result<bool, String> {
        let mut subs = self.lock();
        let Some(i) = subs.iter().position(|s| s["endpoint"] == endpoint) else { return Ok(false) };
        subs.remove(i);
        self.save(&subs)?;
        Ok(true)
    }

    pub fn update(&self, endpoint: &str, set: &Map<String, Value>) -> Result<Option<Value>, String> {
        let mut subs = self.lock();
        let Some(i) = subs.iter().position(|s| s["endpoint"] == endpoint) else { return Ok(None) };
        for (k, v) in set {
            subs[i][k] = v.clone();
        }
        let out = subs[i].clone();
        self.save(&subs)?;
        Ok(Some(out))
    }

    /// The subscriptions that want `kind` now: not snoozed.
    pub fn targets(&self, kind: &str, now: f64) -> Vec<Value> {
        self.lock()
            .iter()
            .filter(|s| s.get("kinds").and_then(Value::as_array).is_none_or(|k| k.iter().any(|x| x == kind)) && s.get("snooze_until").and_then(Value::as_f64).unwrap_or(0.0) <= now)   // fallback: a subscription with no kinds wants every kind and with no snooze is not snoozed, as Python
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jobrs-push-store-{}", std::process::id())).join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn key() -> String {
        crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat())
    }

    #[test]
    fn subscription_checks_follow_python() {
        let k = json!({"p256dh": key(), "auth": crypto::b64u(&[2u8; 16])});
        let ok = |ep: &str| check_subscription(&json!({"endpoint": ep, "keys": k}), false);
        assert!(ok("https://fcm.googleapis.com/fcm/send/abc").is_ok());
        for bad in ["http://fcm.example/x", "https://localhost/x", "https://127.0.0.1/x", "https://[::1]/x", "https://u:p@fcm.example/x", "not a url"] {
            assert_eq!(ok(bad), Err("bad endpoint".to_string()), "{bad}");
        }
        assert_eq!(check_subscription(&json!({"endpoint": "https://a.example/x", "keys": {"p256dh": "AAAA", "auth": "AAAA"}}), false), Err("bad keys".to_string()));
        assert_eq!(check_subscription(&json!({"endpoint": "https://a.example/x"}), false), Err("bad subscription".to_string()));
        assert!(check_subscription(&json!({"endpoint": "http://127.0.0.1:9/x", "keys": k}), true).is_ok());
        assert!(check_subscription(&json!({"endpoint": "http://10.0.0.1:9/x", "keys": k}), true).is_err());
    }

    #[test]
    fn kinds_are_ordered_deduplicated_and_checked() {
        assert_eq!(check_kinds(&json!(["job", "finished", "job", "narrator"])).unwrap(), vec!["finished", "job"]);
        assert!(check_kinds(&json!(["nope"])).is_err());
        assert!(check_kinds(&json!("job")).is_err());
    }

    #[test]
    fn init_copies_python_state_and_never_writes_it() {
        let src = tmp("py");
        let (d, q) = Vapid::generate().unwrap();
        std::fs::write(src.join("vapid.json"), json!({"private": d, "public": q, "created": 5}).to_string()).unwrap();
        let sub = json!({"endpoint": "https://a.example/x", "keys": {"p256dh": key(), "auth": "x"}, "kinds": ["job"], "snooze_until": 0});
        std::fs::write(src.join("subs.json"), json!([sub]).to_string()).unwrap();
        let before: Vec<_> = ["vapid.json", "subs.json"].iter().map(|f| std::fs::read(src.join(f)).unwrap()).collect();
        let dest = tmp("app").join("state");
        let msg = init(&dest, Some(&src), "https://dash.example").unwrap();
        assert!(msg.contains("1 subscription"), "{msg}");
        let after: Vec<_> = ["vapid.json", "subs.json"].iter().map(|f| std::fs::read(src.join(f)).unwrap()).collect();
        assert_eq!(before, after);
        let s = Store::open(&dest).unwrap();
        assert_eq!(s.vapid().unwrap().public, q);
        assert_eq!(s.contact().unwrap(), "https://dash.example");
        assert_eq!(s.targets("job", 1.0).len(), 1);
        assert_eq!(s.targets("idle", 1.0).len(), 0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dest.join("vapid.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(init(&dest, Some(&src), "https://dash.example").is_err(), "a second install over the first is refused");
        assert!(init(&tmp("bad").join("s"), None, "mailto:me@example.org").is_err());
        // a source without vapid.json is an error, not a new key
        assert!(init(&tmp("none").join("s"), Some(&tmp("empty")), "https://d.example").is_err());
    }

    #[test]
    fn upsert_moves_settings_on_rotation_and_snooze_hides_a_target() {
        let dest = tmp("upsert").join("state");
        init(&dest, None, "https://dash.example").unwrap();
        let s = Store::open(&dest).unwrap();
        s.upsert("https://a.example/1", "p", "a", "Phone", Some(vec!["job".into()]), None).unwrap();
        let moved = s.upsert("https://a.example/2", "p2", "a2", "", None, Some("https://a.example/1")).unwrap();
        assert_eq!((moved["label"].as_str(), moved["kinds"].clone(), s.count()), (Some("Phone"), json!(["job"]), 1));
        s.update("https://a.example/2", json!({"snooze_until": 2000}).as_object().unwrap()).unwrap();
        assert!(s.targets("job", 1000.0).is_empty());
        assert_eq!(s.targets("job", 2000.0).len(), 1);
        assert!(s.remove("https://a.example/2").unwrap());
        assert!(!s.remove("https://a.example/2").unwrap());
        assert_eq!(Store::open(&dest).unwrap().count(), 0);
    }
}
