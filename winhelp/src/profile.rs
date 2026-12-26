//! The helper's own Chrome profile (`vpn-profile`): what it keeps between runs and what it never keeps (spec_vpn_fix4.md, the user's
//! decision of 27 Dec: keep the sign-in, wipe the rest).
//!
//! Kept: `Cookies`, `Local State`, `Preferences`, `Login Data` (which stays empty: the password manager is off). Wiped after every run and
//! every inspect, once Chrome has ended: the caches, History, Visited Links, Top Sites, the sessions, Network Persistent State.
//! Before every launch, `Preferences` is set so that Chrome can never start the VPN client itself, and never saves a password.
use crate::json::{self, Json};
use std::path::{Path, PathBuf};

/// What is deleted after a run, relative to the profile folder. A name that is not there is fine; one that cannot be deleted is an error.
pub const WIPED: &[&str] = &[
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnGraphiteCache",
    "Default/DawnWebGPUCache",
    "Default/Service Worker",
    "Default/History",
    "Default/History-journal",
    "Default/Visited Links",
    "Default/Top Sites",
    "Default/Top Sites-journal",
    "Default/Sessions",
    "Default/Current Session",
    "Default/Last Session",
    "Default/Current Tabs",
    "Default/Last Tabs",
    "Default/Network/Network Persistent State",
    "Default/Network Persistent State",
    "segmentation_platform",
    "Default/Favicons",
    "Default/Shortcuts",
    "Default/Network Action Predictor",
    "Default/DIPS",
    "Default/Network/Reporting and NEL",
    "Default/Network/Trust Tokens",
    "Default/Shared Dictionary",
    "Default/Site Characteristics Database",
    "Default/Web Data",
    "GPUPersistentCache",
    "GraphiteDawnCache",
    "GrShaderCache",
    "ShaderCache",
];

/// What stays (the user's decision), for the README's list and the test.
pub const KEPT: &[&str] = &["Default/Network/Cookies", "Default/Cookies", "Local State", "Default/Preferences", "Default/Login Data"];

fn set(obj: &mut Json, key: &str, v: Json) -> Result<(), String> {
    match obj {
        Json::Obj(kv) => {
            match kv.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = v,
                None => kv.push((key.to_string(), v)),
            }
            Ok(())
        }
        _ => Err(format!("Preferences: {key} is inside something that is not an object")),
    }
}

/// The object under `key`, made if it is not there (or is not an object: Chrome's own file never has that).
fn obj_at<'a>(parent: &'a mut Json, key: &str) -> Result<&'a mut Json, String> {
    let Json::Obj(kv) = parent else { return Err(format!("Preferences: {key} is inside something that is not an object")) };
    if !kv.iter().any(|(k, v)| k == key && matches!(v, Json::Obj(_))) {
        kv.retain(|(k, _)| k != key);
        kv.push((key.to_string(), Json::Obj(Vec::new())));
    }
    match kv.iter_mut().find(|(k, _)| k == key) {
        Some((_, v)) => Ok(v),
        None => Err("Preferences: the object just made is gone".into()),
    }
}

/// Sets what every launch needs in `<profile>/Default/Preferences` (made if there is none): the scheme is blocked in this profile
/// (`protocol_handler.excluded_schemes.<scheme>`), every "always allow" pair is removed, and no password is offered or saved.
pub fn prepare(profile: &Path, scheme: &str) -> Result<(), String> {
    let dir = profile.join("Default");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let file = dir.join("Preferences");
    let mut root = match std::fs::read_to_string(&file) {
        Ok(t) => json::parse(&t).map_err(|e| format!("{} cannot be read: {e}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Json::Obj(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    if !matches!(root, Json::Obj(_)) {
        return Err(format!("{} is not a JSON object", file.display()));
    }
    {
        let ph = obj_at(&mut root, "protocol_handler")?;
        set(obj_at(ph, "excluded_schemes")?, scheme, Json::Bool(true))?;
        if let Json::Obj(kv) = ph {
            kv.retain(|(k, _)| k != "allowed_origin_protocol_pairs");
        }
    }
    set(&mut root, "credentials_enable_service", Json::Bool(false))?;
    set(obj_at(&mut root, "profile")?, "password_manager_enabled", Json::Bool(false))?;
    let tmp = file.with_extension("new");
    std::fs::write(&tmp, root.write()).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("cannot replace {}: {e}", file.display()))
}

/// Cuts `Preferences` down to what the helper itself set: Chrome fills it with the sites it saw (engagement, zoom, content settings).
fn scrub_preferences(profile: &Path) -> Result<(), String> {
    let file = profile.join("Default").join("Preferences");
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Default/Preferences ({:?})", e.kind())),
    };
    let root = json::parse(&text).map_err(|_| "Default/Preferences (not JSON)".to_string())?;
    let mut keep = Json::Obj(Vec::new());
    if let Some(ph) = root.get("protocol_handler").and_then(|p| p.get("excluded_schemes")) {
        set(obj_at(&mut keep, "protocol_handler")?, "excluded_schemes", ph.clone())?;
    }
    if let Some(v) = root.get("credentials_enable_service") {
        set(&mut keep, "credentials_enable_service", v.clone())?;
    }
    if let Some(v) = root.get("profile").and_then(|p| p.get("password_manager_enabled")) {
        set(obj_at(&mut keep, "profile")?, "password_manager_enabled", v.clone())?;
    }
    let tmp = file.with_extension("new");
    std::fs::write(&tmp, keep.write()).map_err(|e| format!("Default/Preferences ({:?})", e.kind()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("Default/Preferences ({:?})", e.kind()))
}

/// Deletes what is wiped, and cuts `Preferences` to the helper's own keys. Every name is tried; the error names each one that could
/// not be deleted (not what was in it).
pub fn wipe(profile: &Path) -> Result<(), String> {
    let mut failed: Vec<String> = Vec::new();
    if let Err(e) = scrub_preferences(profile) {
        failed.push(e);
    }
    for rel in WIPED {
        let p: PathBuf = rel.split('/').fold(profile.to_path_buf(), |a, s| a.join(s));
        let r = match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p),
            Ok(_) => std::fs::remove_file(&p),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            failed.push(format!("{rel} ({})", e.kind()));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("the profile could not be wiped: {}", failed.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("winhelp-profile-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok(); // fallback: no earlier folder is the usual case
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn pref(d: &Path) -> Json {
        json::parse(&std::fs::read_to_string(d.join("Default").join("Preferences")).unwrap()).unwrap()
    }

    /// The reviewer's seed: "always allow" for the scheme from the portal's origin, as the user's own Chrome would hold it.
    const SEEDED: &str = r#"{"protocol_handler":{"allowed_origin_protocol_pairs":{"http://127.0.0.1:1":{"f5-vpn":true},"https://x.test":{"other":true}},"excluded_schemes":{"mailto":false}},"credentials_enable_service":true,"profile":{"password_manager_enabled":true,"name":"keep"},"homepage":"keep"}"#;

    #[test]
    fn preferences_block_the_scheme_forget_every_allow_and_turn_the_password_manager_off() {
        let d = scratch("prefs");
        std::fs::create_dir_all(d.join("Default")).unwrap();
        std::fs::write(d.join("Default").join("Preferences"), SEEDED).unwrap();
        prepare(&d, "f5-vpn").unwrap();
        let p = pref(&d);
        let ph = p.get("protocol_handler").unwrap();
        assert_eq!(ph.get("excluded_schemes").unwrap().get("f5-vpn").unwrap().as_bool(), Some(true));
        assert_eq!(ph.get("excluded_schemes").unwrap().get("mailto").unwrap().as_bool(), Some(false), "other entries stay");
        assert!(ph.get("allowed_origin_protocol_pairs").is_none(), "every allowed pair is gone, whatever its scheme");
        assert_eq!(p.get("credentials_enable_service").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("password_manager_enabled").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("name").unwrap().as_str(), Some("keep"));
        assert_eq!(p.get("homepage").unwrap().as_str(), Some("keep"));
        // again: the same
        prepare(&d, "f5-vpn").unwrap();
        assert_eq!(pref(&d), p);
    }

    #[test]
    fn a_new_profile_gets_the_preferences_and_a_damaged_file_is_an_error() {
        let d = scratch("new");
        prepare(&d, "f5-vpn").unwrap();
        assert_eq!(pref(&d).get("protocol_handler").unwrap().get("excluded_schemes").unwrap().get("f5-vpn").unwrap().as_bool(), Some(true));
        std::fs::write(d.join("Default").join("Preferences"), "{not json").unwrap();
        assert!(prepare(&d, "f5-vpn").unwrap_err().contains("cannot be read"));
        std::fs::write(d.join("Default").join("Preferences"), "[1]").unwrap();
        assert!(prepare(&d, "f5-vpn").unwrap_err().contains("not a JSON object"));
    }

    #[test]
    fn the_wipe_deletes_the_listed_files_and_keeps_the_sign_in() {
        let d = scratch("wipe");
        let mk = |rel: &str| {
            let p = rel.split('/').fold(d.clone(), |a, s| a.join(s));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        };
        for rel in WIPED {
            mk(&format!("{rel}/inner")); // a folder with a file in it, or a name that is a folder here
        }
        for rel in ["Default/History", "Default/Visited Links", "Default/Sessions/Current Session", "Default/Sessions/Last Session", "Default/Cache/Cache_Data/data_2"] {
            let p = rel.split('/').fold(d.clone(), |a, s| a.join(s));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").ok(); // the History folder above has a file in it; this writes where it can
        }
        for rel in KEPT {
            mk(rel);
        }
        std::fs::write(d.join("Default").join("Preferences"), "{}").unwrap();
        wipe(&d).unwrap();
        for rel in WIPED {
            let p = rel.split('/').fold(d.clone(), |a, s| a.join(s));
            assert!(!p.exists(), "{rel} is still there");
        }
        for rel in KEPT {
            let p = rel.split('/').fold(d.clone(), |a, s| a.join(s));
            assert!(p.exists(), "{rel} was deleted");
        }
        wipe(&d).unwrap(); // nothing left to delete is fine
    }

    /// What Chrome writes into Preferences while it runs (the sites it saw) is gone after the wipe; the helper's own keys stay.
    #[test]
    fn the_wipe_cuts_preferences_to_the_helpers_own_keys() {
        let d = scratch("scrub");
        std::fs::create_dir_all(d.join("Default")).unwrap();
        let p = r#"{"protocol_handler":{"excluded_schemes":{"f5-vpn":true},"allowed_origin_protocol_pairs":{"http://127.0.0.1:1":{"f5-vpn":true}}},"credentials_enable_service":false,"profile":{"password_manager_enabled":false,"name":"x"},"media_engagement":{"http://127.0.0.1:61350,*":{"lifetime":1}},"partition":{"per_host_zoom_levels":{"x":{"127.0.0.1":1}}}}"#;
        std::fs::write(d.join("Default").join("Preferences"), p).unwrap();
        wipe(&d).unwrap();
        let after = std::fs::read_to_string(d.join("Default").join("Preferences")).unwrap();
        assert_eq!(after, r#"{"protocol_handler":{"excluded_schemes":{"f5-vpn":true}},"credentials_enable_service":false,"profile":{"password_manager_enabled":false}}"#);
        std::fs::write(d.join("Default").join("Preferences"), "{broken").unwrap();
        assert!(wipe(&d).unwrap_err().contains("Default/Preferences"));
    }

    #[test]
    fn a_name_that_cannot_be_deleted_is_an_error_naming_it() {
        let d = scratch("wipe-fail");
        let hist = d.join("Default").join("History");
        std::fs::create_dir_all(&hist).unwrap();
        let f = hist.join("locked");
        std::fs::write(&f, "x").unwrap();
        // a read-only folder cannot lose its file (on Linux; on Windows a file held open cannot be deleted)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o500)).unwrap();
            if std::fs::remove_file(&f).is_ok() {
                return; // running as a user who can delete anyway (root): the case cannot be made
            }
            let e = wipe(&d).unwrap_err();
            std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(e.contains("Default/History") && e.starts_with("the profile could not be wiped"), "{e}");
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let _held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&f).unwrap(); // no sharing: no delete
            let e = wipe(&d).unwrap_err();
            assert!(e.contains("Default/History"), "{e}");
        }
    }
}
