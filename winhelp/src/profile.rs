//! The helper's own Chrome profile (`vpn-profile`): what it keeps between runs and what it never keeps (spec_vpn_fix5.md).
//!
//! An allow-list: after every run (and before every launch) everything in the profile folder is deleted except `KEPT` (the cookie
//! store, `Local State` for the key that opens it, and `Preferences`, which is cut to the helper's own keys). A link or junction found
//! on the way down is never followed or deleted: it is an error. Before every launch, `Preferences` is set with exactly one "allow"
//! pair (the portal's origin and the client's scheme), so that Chrome opens the VPN client for the portal as when the user clicks and
//! asks about nothing else, and never saves a password.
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

#[cfg(windows)]
#[repr(C)]
struct ByHandleInfo {
    attributes: u32,
    times: [u32; 6],
    volume: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[cfg(windows)]
extern "system" {
    fn GetFileInformationByHandle(h: isize, info: *mut ByHandleInfo) -> i32;
}

/// On the open handle: a plain file (not a reparse point) with exactly one name.
fn check_handle(f: &std::fs::File) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the handle of an open file and a writable structure of the size the call fills
        let mut info: ByHandleInfo = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(f.as_raw_handle() as isize, &mut info) } == 0 {
            return Err(format!("cannot ask about the new file: {}", std::io::Error::last_os_error()));
        }
        if info.attributes & 0x400 != 0 {
            return Err("the new file is a reparse point".into());
        }
        if info.links != 1 {
            return Err(format!("the new file has {} names, not 1", info.links));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt as _;
        let m = f.metadata().map_err(|e| format!("cannot ask about the new file: {e}"))?;
        if !m.is_file() {
            return Err("the new file is not a plain file".into());
        }
        if m.nlink() != 1 {
            return Err(format!("the new file has {} names, not 1", m.nlink()));
        }
        Ok(())
    }
}

/// Makes `path` as a new file (it must not exist: a link or any file at that name is an error, never followed), checks the open handle,
/// writes `bytes` through it and flushes. The caller renames it into place.
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        o.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let mut f = o.open(path).map_err(|e| format!("cannot make {}: {e}", path.display()))?;
    let r = check_handle(&f).and_then(|()| f.write_all(bytes).and_then(|()| f.sync_all()).map_err(|e| format!("cannot write {}: {e}", path.display())));
    drop(f);
    if let Err(e) = r {
        // fallback: the new file is ours and failed; it is removed, and the failure is the error
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// A name nobody can know beforehand: `base`, a random part from the clock, the process and the system's hash seed, and `.new`.
fn temp_name(base: &str) -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())); // fallback: a clock before 1970 adds nothing; the seed and the process id remain
    h.write_u32(std::process::id());
    format!("{base}.{:016x}.new", h.finish())
}

/// Puts `bytes` at `file`: written to a new file of a random name beside it (exclusively created, handle-checked), then renamed over it.
fn replace_file(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = file.parent().ok_or("a profile file has no folder")?;
    let tmp = dir.join(temp_name(&file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())); // fallback: a path with no name gets a bare temporary name
    write_new(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, file) {
        // fallback: the temporary file is ours and could not be moved; it is removed, and the failure is the error
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace {}: {e}", file.display()));
    }
    Ok(())
}

/// Every folder and kept file the helper reads or writes by name (`Default`, `Default/Network`, `Preferences`, the kept files) is tested
/// for a link before anything is read, written or deleted through it: a link on any of them is an error, never followed.
fn check_no_links(profile: &Path) -> Result<(), String> {
    let mut rels: Vec<String> = vec!["Default".into(), "Default/Network".into()];
    rels.extend(KEPT.iter().map(|k| k.to_string()));
    for rel in rels {
        let p = rel.split('/').fold(profile.to_path_buf(), |a, c| a.join(c));
        match std::fs::symlink_metadata(&p) {
            Ok(m) if is_link(&m) => return Err(format!("the profile could not be used: {} is a link, not followed", shown(&rel))),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("the profile could not be used: {} ({:?})", shown(&rel), e.kind())),
        }
    }
    Ok(())
}

/// Sets what every launch needs in `<profile>/Default/Preferences` (made if there is none): `protocol_handler.allowed_origin_protocol_pairs`
/// is exactly `{ origin: { scheme: true } }` (every other pair is removed), and no password is offered or saved.
pub fn prepare(profile: &Path, origin: &str, scheme: &str) -> Result<(), String> {
    // the profile folder itself, as `wipe` tests it, before anything is made or written under it
    // fallback: a folder that cannot be asked about (or is not there yet) is left to the calls below, which fail on it by name
    if let Ok(m) = std::fs::symlink_metadata(profile) {
        if is_link(&m) {
            return Err("the profile could not be wiped: the profile folder is a link, not followed".into());
        }
    }
    check_no_links(profile)?;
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
        set(ph, "allowed_origin_protocol_pairs", Json::Obj(vec![(origin.to_string(), Json::Obj(vec![(scheme.to_string(), Json::Bool(true))]))]))?;
    }
    set(&mut root, "credentials_enable_service", Json::Bool(false))?;
    set(obj_at(&mut root, "profile")?, "password_manager_enabled", Json::Bool(false))?;
    // no address or card is offered or saved either
    set(obj_at(&mut root, "autofill")?, "profile_enabled", Json::Bool(false))?;
    set(obj_at(&mut root, "autofill")?, "credit_card_enabled", Json::Bool(false))?;
    replace_file(&file, root.write().as_bytes())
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
    if let Some(v) = root.get("credentials_enable_service") {
        set(&mut keep, "credentials_enable_service", v.clone())?;
    }
    if let Some(v) = root.get("profile").and_then(|p| p.get("password_manager_enabled")) {
        set(obj_at(&mut keep, "profile")?, "password_manager_enabled", v.clone())?;
    }
    for k in ["profile_enabled", "credit_card_enabled"] {
        if let Some(v) = root.get("autofill").and_then(|p| p.get(k)) {
            set(obj_at(&mut keep, "autofill")?, k, v.clone())?;
        }
    }
    replace_file(&file, keep.write().as_bytes()).map_err(|_| "Default/Preferences (could not be replaced)".to_string())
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
    check_no_links(profile).map_err(|e| e.replace("could not be used", "could not be wiped"))?;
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
    fn preferences_hold_exactly_one_allow_pair_and_the_password_manager_is_off() {
        let d = scratch("prefs");
        std::fs::create_dir_all(d.join("Default")).unwrap();
        std::fs::write(d.join("Default").join("Preferences"), SEEDED).unwrap();
        prepare(&d, "https://portal.test", "f5-vpn").unwrap();
        let p = pref(&d);
        let ph = p.get("protocol_handler").unwrap();
        assert_eq!(ph.get("excluded_schemes").unwrap().get("mailto").unwrap().as_bool(), Some(false), "other entries stay");
        // the seeded pairs (another origin, another scheme) are gone; the one pair is the portal's and the client's scheme
        assert_eq!(ph.get("allowed_origin_protocol_pairs").unwrap().write(), r#"{"https://portal.test":{"f5-vpn":true}}"#);
        assert_eq!(p.get("credentials_enable_service").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("password_manager_enabled").unwrap().as_bool(), Some(false));
        assert_eq!(p.get("profile").unwrap().get("name").unwrap().as_str(), Some("keep"));
        assert_eq!(p.get("homepage").unwrap().as_str(), Some("keep"));
        // again: the same
        prepare(&d, "https://portal.test", "f5-vpn").unwrap();
        assert_eq!(pref(&d), p);
    }

    #[test]
    fn a_new_profile_gets_the_preferences_and_a_damaged_file_is_an_error() {
        let d = scratch("new");
        prepare(&d, "https://portal.test", "f5-vpn").unwrap();
        assert!(pref(&d).get("protocol_handler").unwrap().get("excluded_schemes").is_none());
        std::fs::write(d.join("Default").join("Preferences"), "{not json").unwrap();
        assert!(prepare(&d, "https://portal.test", "f5-vpn").unwrap_err().contains("cannot be read"));
        std::fs::write(d.join("Default").join("Preferences"), "[1]").unwrap();
        assert!(prepare(&d, "https://portal.test", "f5-vpn").unwrap_err().contains("not a JSON object"));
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

    /// A name from a page (an origin in an IndexedDB folder name) is never put in the error.
    /// S1: `Default` (or `Network`, or a kept file) as a link to a folder holding another profile's Preferences: the scrub and the launch
    /// preparation refuse, and that file is not read, cut or replaced.
    #[test]
    fn a_link_on_a_path_the_scrub_uses_is_refused_before_anything_is_touched() {
        for place in ["Default", "Default/Network", "Local State"] {
            let d = scratch(&format!("s1-{}", place.replace('/', "-").replace(' ', "")));
            let other = scratch(&format!("s1-other-{}", place.replace('/', "-").replace(' ', "")));
            let marker = r#"{"marker":"another profile","autofill":{"profile_enabled":true}}"#;
            std::fs::create_dir_all(other.join("Default")).unwrap();
            std::fs::write(other.join("Default").join("Preferences"), marker).unwrap();
            std::fs::write(other.join("Local State"), marker).unwrap();
            let at = place.split('/').fold(d.clone(), |a, c| a.join(c));
            if place == "Default/Network" {
                std::fs::create_dir_all(d.join("Default")).unwrap();
            }
            let target = if place == "Default" { other.clone() } else if place == "Local State" { other.join("Local State") } else { other.join("Default") };
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &at).unwrap();
            #[cfg(windows)]
            {
                let out = if target.is_dir() { std::process::Command::new("cmd").args(["/C", "mklink", "/J", at.to_str().unwrap(), target.to_str().unwrap()]).output().unwrap() } else { std::process::Command::new("cmd").args(["/C", "mklink", at.to_str().unwrap(), target.to_str().unwrap()]).output().unwrap() };
                if !out.status.success() && !target.is_dir() {
                    continue; // a file symlink needs a privilege this account may not hold
                }
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            }
            assert!(wipe(&d).is_err(), "{place}: wipe");
            assert!(prepare(&d, "https://o.test", "f5-vpn").is_err(), "{place}: prepare");
            assert_eq!(std::fs::read_to_string(other.join("Default").join("Preferences")).unwrap(), marker, "{place}: another profile's Preferences was touched");
            assert_eq!(std::fs::read_to_string(other.join("Local State")).unwrap(), marker, "{place}: another profile's Local State was touched");
        }
    }

    /// C2: a profile file is made exclusively, checked on its handle, and written through it: a symlink or a hard link at the name it would
    /// take (the old fixed `Preferences.new`, or a name guessed) is an error and the file it points to is unchanged.
    #[test]
    fn a_link_at_the_name_of_a_new_profile_file_is_never_written_through() {
        let d = scratch("c2");
        let outside = scratch("c2-outside").join("precious.txt");
        std::fs::write(&outside, "do not change").unwrap();
        std::fs::create_dir_all(d.join("Default")).unwrap();
        std::fs::write(d.join("Default").join("Preferences"), "{}").unwrap();
        let fixed = d.join("Default").join("Preferences.new");
        // a hard link at the old fixed name: the run goes on (it writes at a random name), and the other name's content is unchanged
        std::fs::hard_link(&outside, &fixed).unwrap();
        prepare(&d, "https://o.test", "f5-vpn").unwrap();
        wipe(&d).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "do not change");
        // a guessed name: written to by name, every kind of thing there is refused
        std::fs::hard_link(&outside, &fixed).unwrap();
        assert!(write_new(&fixed, b"X").unwrap_err().contains("cannot make"));
        std::fs::remove_file(&fixed).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &fixed).unwrap();
            assert!(write_new(&fixed, b"X").is_err());
            std::fs::remove_file(&fixed).unwrap();
        }
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&outside, &fixed).is_ok() {
            assert!(write_new(&fixed, b"X").is_err());
            std::fs::remove_file(&fixed).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "do not change");
        // the handle check: a file with two names is refused
        let two = d.join("two");
        std::fs::write(&two, "x").unwrap();
        std::fs::hard_link(&two, d.join("two-b")).unwrap();
        assert!(check_handle(&std::fs::File::open(&two).unwrap()).unwrap_err().contains("2 names"));
        assert!(check_handle(&std::fs::File::open(d.join("Default").join("Preferences")).unwrap()).is_ok());
        // names are random
        assert_ne!(temp_name("Preferences"), temp_name("Preferences"));
    }

    /// The profile folder itself a link (symlink, or junction on Windows) to a folder holding a marker `Default/Preferences`: `prepare` refuses
    /// as `wipe` does, and the marker is unchanged.
    #[test]
    fn prepare_refuses_a_profile_folder_that_is_a_link() {
        let outside = scratch("prep-outside");
        mk(&outside, "Default/Preferences", r#"{"marker":"outside"}"#);
        let at = scratch("prep-link").with_extension("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &at).unwrap();
        #[cfg(windows)]
        {
            let o = std::process::Command::new("cmd").args(["/C", "mklink", "/J", at.to_str().unwrap(), outside.to_str().unwrap()]).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
        let e = prepare(&at, "https://o.test", "f5-vpn").unwrap_err();
        assert_eq!(e, wipe(&at).unwrap_err(), "the same words as wipe");
        assert_eq!(std::fs::read_to_string(outside.join("Default").join("Preferences")).unwrap(), r#"{"marker":"outside"}"#);
        assert_eq!(std::fs::read_dir(outside.join("Default")).unwrap().count(), 1, "nothing was made beside it");
    }

    #[test]
    fn preferences_turn_autofill_off_and_keep_only_that_after_the_wipe() {
        let d = scratch("autofill");
        prepare(&d, "https://o.test", "f5-vpn").unwrap();
        let p = pref(&d);
        assert_eq!(p.get("autofill").and_then(|a| a.get("profile_enabled")), Some(&Json::Bool(false)));
        assert_eq!(p.get("autofill").and_then(|a| a.get("credit_card_enabled")), Some(&Json::Bool(false)));
        wipe(&d).unwrap();
        assert_eq!(pref(&d).get("autofill").and_then(|a| a.get("profile_enabled")), Some(&Json::Bool(false)));
    }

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
