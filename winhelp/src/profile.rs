//! The helper's own Chrome profile (`vpn-profile`): what it keeps between runs and what it never keeps (spec_vpn_fix5.md).
//!
//! An allow-list: after every run (and before every launch) everything in the profile folder is deleted except `KEPT` (the cookie
//! store, `Local State` for the key that opens it, and `Preferences`, which is cut to the helper's own keys). A link or junction found
//! on the way down is never followed or deleted: it is an error. Before every launch, `Preferences` is set so that Chrome never starts
//! the VPN client from an "always allow" pair, and never saves a password.
use crate::json::{self, Json};
use std::path::Path;

/// What stays, relative to the profile folder, `/` between names (compared without regard to case): Chrome 159's cookie store and its
/// journal, `Local State` (the key that opens the cookies) and `Preferences` (cut to the helper's keys). Everything else is deleted.
pub const KEPT: &[&str] = &["Local State", "Default/Preferences", "Default/Network/Cookies", "Default/Network/Cookies-journal"];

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

/// Sets what every launch needs in `<profile>/Default/Preferences` (made if there is none): every "always allow" pair for a protocol
/// is removed (with one, Chrome starts the program with no dialog), and no password is offered or saved. (`excluded_schemes` does
/// nothing in Chrome 159: measured, so it is not set.)
pub fn prepare(profile: &Path) -> Result<(), String> {
    refuse_links(profile)?;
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
        if let Json::Obj(kv) = ph {
            kv.retain(|(k, _)| k != "allowed_origin_protocol_pairs");
        }
    }
    set(&mut root, "credentials_enable_service", Json::Bool(false))?;
    set(obj_at(&mut root, "profile")?, "password_manager_enabled", Json::Bool(false))?;
    write_new(&file, root.write().as_bytes()).map_err(|e| format!("cannot write {}: {e}", file.display()))
}

/// The names below the profile folder that the helper writes through: each component of the way, and the temporary file.
const WRITTEN: &[&str] = &["Default", "Default/Preferences", "Default/Preferences.new"];

/// Refuses the profile folder, or any name the helper writes through (`WRITTEN`), if it is a link of any kind (symbolic link, junction, any
/// reparse point). Called before any write: a link would send the write to another folder (spec fix 6, 6a.4). A name that is not there is fine.
fn refuse_links(profile: &Path) -> Result<(), String> {
    let check = |p: &Path, shown: &str| -> Result<(), String> {
        match std::fs::symlink_metadata(p) {
            Ok(m) if is_link(&m) => Err(format!("the profile was not written: {shown} is a link, not followed")),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("the profile was not written: {shown} ({:?})", e.kind())),
        }
    };
    check(profile, "the profile folder")?;
    for rel in WRITTEN {
        check(&rel.split('/').fold(profile.to_path_buf(), |a, s| a.join(s)), rel)?;
    }
    Ok(())
}

/// Writes `file` through a new temporary file (`<file>.new`) that is made fresh (it fails if the name exists: a link there is never written
/// through; a stale regular file is removed first) and is moved over `file`.
fn write_new(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = file.with_extension("new");
    match std::fs::symlink_metadata(&tmp) {
        Ok(m) if is_link(&m) => return Err(std::io::Error::other("the temporary file is a link")),
        Ok(_) => std::fs::remove_file(&tmp)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    f.write_all(bytes)?;
    drop(f);
    std::fs::rename(&tmp, file)
}

/// Cuts `Preferences` down to what the helper itself set: Chrome fills it with the sites it saw (engagement, zoom, content settings).
fn scrub_preferences(profile: &Path) -> Result<(), String> {
    refuse_links(profile).map_err(|e| e.replace("the profile was not written: ", ""))?;
    let file = profile.join("Default").join("Preferences");
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Default/Preferences ({:?})", e.kind())),
    };
    let root = json::parse(&text).map_err(|_| "Default/Preferences (not JSON)".to_string())?;
    let mut keep = Json::Obj(Vec::new());
    if let Some(v) = root.get("credentials_enable_service") {
        set(&mut keep, "credentials_enable_service", v.clone())?;
    }
    if let Some(v) = root.get("profile").and_then(|p| p.get("password_manager_enabled")) {
        set(obj_at(&mut keep, "profile")?, "password_manager_enabled", v.clone())?;
    }
    write_new(&file, keep.write().as_bytes()).map_err(|e| format!("Default/Preferences ({:?})", e.kind()))
}

fn is_kept(rel: &str) -> bool {
    KEPT.iter().any(|k| k.eq_ignore_ascii_case(rel))
}

/// Whether a kept file lies below this folder.
fn holds_kept(rel: &str) -> bool {
    KEPT.iter().any(|k| k.len() > rel.len() && k.as_bytes()[rel.len()] == b'/' && k[..rel.len()].eq_ignore_ascii_case(rel))
}

/// Whether the entry is a link of any kind (symbolic link, junction, any reparse point): never followed.
fn is_link(m: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}

/// A name for a message: the first two components only (deeper names carry the origins a page used).
fn shown(rel: &str) -> String {
    rel.split('/').take(2).collect::<Vec<_>>().join("/")
}

/// Deletes a folder and all below it; a link is an error and is left alone.
fn remove_tree(path: &Path, rel: &str, failed: &mut Vec<String>) {
    let entries = match std::fs::read_dir(path) {
        Ok(r) => r,
        Err(e) => {
            failed.push(format!("{} ({:?})", shown(rel), e.kind()));
            return;
        }
    };
    let before = failed.len();
    for entry in entries {
        let entry = match entry {
            Ok(x) => x,
            Err(e) => {
                failed.push(format!("{} ({:?})", shown(rel), e.kind()));
                continue;
            }
        };
        let p = entry.path();
        let r = format!("{rel}/{}", entry.file_name().to_string_lossy());
        match std::fs::symlink_metadata(&p) {
            Ok(m) if is_link(&m) => failed.push(format!("{} (a link, not followed)", shown(&r))),
            Ok(m) if m.is_dir() => remove_tree(&p, &r, failed),
            Ok(_) => {
                if let Err(e) = std::fs::remove_file(&p) {
                    failed.push(format!("{} ({:?})", shown(&r), e.kind()));
                }
            }
            Err(e) => failed.push(format!("{} ({:?})", shown(&r), e.kind())),
        }
    }
    if failed.len() == before {
        if let Err(e) = std::fs::remove_dir(path) {
            failed.push(format!("{} ({:?})", shown(rel), e.kind()));
        }
    }
}

/// One level of the walk down to the kept files: everything not kept is deleted, and a folder with a kept file below it is entered.
fn sweep(dir: &Path, rel: &str, failed: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) => {
            failed.push(format!("{} ({:?})", if rel.is_empty() { "the profile folder".to_string() } else { shown(rel) }, e.kind()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(x) => x,
            Err(e) => {
                failed.push(format!("{} ({:?})", shown(rel), e.kind()));
                continue;
            }
        };
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let m = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) => {
                failed.push(format!("{} ({:?})", shown(&r), e.kind()));
                continue;
            }
        };
        if is_link(&m) {
            failed.push(format!("{} (a link, not followed)", shown(&r)));
        } else if m.is_dir() {
            if holds_kept(&r) {
                sweep(&p, &r, failed);
            } else {
                remove_tree(&p, &r, failed);
            }
        } else if !is_kept(&r) {
            if let Err(e) = std::fs::remove_file(&p) {
                failed.push(format!("{} ({:?})", shown(&r), e.kind()));
            }
        }
    }
}

/// Deletes everything in the profile folder but `KEPT`, and cuts `Preferences` to the helper's own keys. A link anywhere on the way
/// down (the folder itself included) is an error and is not followed. Every name is tried; the error names each one that could not be
/// deleted (the first two components, never what was in it). No folder is no error.
pub fn wipe(profile: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(profile) {
        Ok(m) if is_link(&m) => return Err("the profile could not be wiped: the profile folder is a link, not followed".into()),
        Ok(m) if !m.is_dir() => return Err("the profile could not be wiped: the profile folder is a file".into()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the profile could not be wiped: the profile folder ({:?})", e.kind())),
    }
    let mut failed: Vec<String> = Vec::new();
    if let Err(e) = scrub_preferences(profile) {
        failed.push(e);
    }
    sweep(profile, "", &mut failed);
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("the profile could not be wiped: {}", failed.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
        prepare(&d).unwrap();
        let p = pref(&d);
        let ph = p.get("protocol_handler").unwrap();
        assert!(ph.get("excluded_schemes").unwrap().get("f5-vpn").is_none(), "no excluded scheme is set: it does nothing in Chrome 159");
        assert_eq!(ph.get("excluded_schemes").unwrap().get("mailto").unwrap().as_bool(), Some(false), "other entries stay");
        assert!(ph.get("allowed_origin_protocol_pairs").is_none(), "every allowed pair is gone, whatever its scheme");
        assert_eq!(p.get("credentials_enable_service").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("password_manager_enabled").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("name").unwrap().as_str(), Some("keep"));
        assert_eq!(p.get("homepage").unwrap().as_str(), Some("keep"));
        // again: the same
        prepare(&d).unwrap();
        assert_eq!(pref(&d), p);
    }

    #[test]
    fn a_new_profile_gets_the_preferences_and_a_damaged_file_is_an_error() {
        let d = scratch("new");
        prepare(&d).unwrap();
        assert!(pref(&d).get("protocol_handler").unwrap().get("excluded_schemes").is_none());
        std::fs::write(d.join("Default").join("Preferences"), "{not json").unwrap();
        assert!(prepare(&d).unwrap_err().contains("cannot be read"));
        std::fs::write(d.join("Default").join("Preferences"), "[1]").unwrap();
        assert!(prepare(&d).unwrap_err().contains("not a JSON object"));
    }

    fn mk(d: &Path, rel: &str, body: &str) {
        let p = rel.split('/').fold(d.to_path_buf(), |a, s| a.join(s));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    /// Allow-list: only `KEPT` is left, whatever else is there, however deep, whatever it is called.
    #[test]
    fn the_wipe_deletes_everything_but_the_kept_files() {
        let d = scratch("wipe");
        for rel in KEPT {
            mk(&d, rel, "keep");
        }
        for rel in [
            "Default/IndexedDB/https_site.test_0.indexeddb.leveldb/000003.log",
            "Default/Local Storage/leveldb/000003.log",
            "Default/Session Storage/000003.log",
            "Default/File System/000/t/00/00000000",
            "Default/Service Worker/CacheStorage/a/b",
            "Default/History",
            "Default/Favicons",
            "Default/Network/Network Persistent State",
            "Default/Network/Cookies.tmp",
            "Default/Login Data",
            "Default/Some New Folder In A Later Chrome/x/y/z",
            "BrowserMetrics/x.pma",
            "Crashpad/reports/x.dmp",
            "extensions_crx_cache/x",
            "First Run",
            "Last Version",
        ] {
            mk(&d, rel, "secret");
        }
        std::fs::write(d.join("Default").join("Preferences"), "{}").unwrap();
        wipe(&d).unwrap();
        let mut left: Vec<String> = Vec::new();
        fn walk(p: &Path, rel: &str, out: &mut Vec<String>) {
            for e in std::fs::read_dir(p).unwrap() {
                let e = e.unwrap();
                let r = if rel.is_empty() { e.file_name().to_string_lossy().into_owned() } else { format!("{rel}/{}", e.file_name().to_string_lossy()) };
                if e.path().is_dir() {
                    walk(&e.path(), &r, out);
                } else {
                    out.push(r);
                }
            }
        }
        walk(&d, "", &mut left);
        left.sort();
        let mut want: Vec<String> = KEPT.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(left, want);
        for rel in KEPT {
            let p = rel.split('/').fold(d.clone(), |a, s| a.join(s));
            if !rel.ends_with("Preferences") {
                assert_eq!(std::fs::read_to_string(p).unwrap(), "keep", "{rel} kept as it was");
            }
        }
        wipe(&d).unwrap(); // nothing left to delete is fine
        assert!(wipe(&d.join("no-such-folder")).is_ok(), "no profile folder yet is no error");
    }

    /// A link (symlink on Linux, junction on Windows) anywhere on the way down is not followed, not deleted, and an error.
    #[test]
    fn a_link_in_the_profile_is_not_followed_and_is_an_error() {
        let outside = scratch("link-outside");
        mk(&outside, "precious.txt", "do not delete");
        for place in ["top", "inner", "kept-parent", "root"] {
            let d = scratch(&format!("link-{place}"));
            mk(&d, "Default/Network/Cookies", "keep");
            std::fs::write(d.join("Default").join("Preferences"), "{}").unwrap();
            let (at, root) = match place {
                "top" => (d.join("Other"), d.clone()),
                "inner" => {
                    mk(&d, "Cache/a/b", "x");
                    (d.join("Cache").join("a").join("link"), d.clone())
                }
                "kept-parent" => (d.join("Default").join("Network").join("link"), d.clone()),
                _ => (d.with_extension("link"), d.with_extension("link")),
            };
            #[cfg(unix)]
            std::os::unix::fs::symlink(if place == "root" { &d } else { &outside }, &at).unwrap();
            #[cfg(windows)]
            {
                let target = if place == "root" { d.clone() } else { outside.clone() };
                let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J", at.to_str().unwrap(), target.to_str().unwrap()]).output().unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            }
            let e = wipe(&root).unwrap_err();
            assert!(e.contains("link, not followed") || e.contains("is a link"), "{place}: {e}");
            assert!(outside.join("precious.txt").exists(), "{place}: the link was followed");
            assert_eq!(std::fs::read_to_string(outside.join("precious.txt")).unwrap(), "do not delete");
        }
    }

    fn link_dir(at: &Path, target: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, at).unwrap();
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J", at.to_str().unwrap(), target.to_str().unwrap()]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        }
    }

    /// Spec fix 6, 6a.4: the links are looked for before any write. With `Default` linked to another folder, neither `prepare` nor `wipe`
    /// touches that folder's `Preferences`; and a linked `Preferences.new` is not written through (unix: a symlink; Windows has junctions for folders only).
    #[test]
    fn nothing_is_written_through_a_link() {
        let outside = scratch("wlink-outside");
        mk(&outside, "Preferences", r#"{"theirs":1}"#);
        let d = scratch("wlink-default");
        link_dir(&d.join("Default"), &outside);
        let e = prepare(&d).unwrap_err();
        assert!(e.contains("is a link"), "{e}");
        let e = wipe(&d).unwrap_err();
        assert!(e.contains("link"), "{e}");
        assert_eq!(std::fs::read_to_string(outside.join("Preferences")).unwrap(), r#"{"theirs":1}"#, "the other folder's file was written");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1, "nothing was added to the other folder");
        #[cfg(unix)]
        {
            let target = scratch("wlink-target");
            mk(&target, "t.txt", "precious");
            let d = scratch("wlink-new");
            mk(&d, "Default/Preferences", "{}");
            std::os::unix::fs::symlink(target.join("t.txt"), d.join("Default").join("Preferences.new")).unwrap();
            assert!(prepare(&d).unwrap_err().contains("is a link"));
            assert!(wipe(&d).unwrap_err().contains("link"));
            assert_eq!(std::fs::read_to_string(target.join("t.txt")).unwrap(), "precious");
        }
    }

    /// A name from a page (an origin in an IndexedDB folder name) is never put in the error.
    #[test]
    fn an_error_shows_only_the_first_two_components() {
        assert_eq!(shown("Default/IndexedDB/https_secret.test_0.leveldb/x"), "Default/IndexedDB");
        assert_eq!(shown("Crashpad"), "Crashpad");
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
        assert_eq!(after, r#"{"credentials_enable_service":false,"profile":{"password_manager_enabled":false}}"#);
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
