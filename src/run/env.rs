//! The environment a job gets: thread variables, PATH additions and the pool hook.

use crate::core::Error;
use crate::core::state::{write_atomic, Mode, State};
use crate::core::Result;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const THREAD_VARS: [&str; 8] =
    ["OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS", "NUMEXPR_NUM_THREADS", "NUMBA_NUM_THREADS", "POLARS_MAX_THREADS", "RAYON_NUM_THREADS", "JOB_THREADS"];

/// What a held job keeps in its environment file: no tokens, keys, agent or conda/pixi activation variables.
const HELD_KEEP: [&str; 15] = [
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM", "TZ", "WSL_INTEROP", "WSL_DISTRO_NAME", "PYTHONPATH", "OMP_WAIT_POLICY",
    "KMP_BLOCKTIME", "JOB_ID", "JOB_PROJECT",
];

/// The hook that gives each multiprocessing worker `JOB_POOL_THREADS` threads (embedded at build time).
pub const SITECUSTOMIZE: &str = include_str!("../../assets/pyhook/sitecustomize.py");

pub fn scrub_env(env: &Map<String, Value>) -> Map<String, Value> {
    env.iter().filter(|(k, _)| HELD_KEEP.contains(&k.as_str()) || THREAD_VARS.contains(&k.as_str()) || k.starts_with("LC_")).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Write the pool hook to `state_dir/pyhook/sitecustomize.py` when it is missing or differs; returns the folder.
pub fn ensure_pyhook(state: &State) -> Result<PathBuf> {
    let dir = state.pyhook_dir();
    let file = dir.join("sitecustomize.py");
    let current = match std::fs::read_to_string(&file) {
        Ok(t) => Some(t),
        // fallback: a hook file that is missing is written below
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io("read", &file, e)),
    };
    if current.as_deref() != Some(SITECUSTOMIZE) {
        crate::core::state::create_dir_all(&dir)?;
        write_atomic(&file, SITECUSTOMIZE.as_bytes(), Mode::Default)?;
    }
    Ok(dir)
}

/// The PATH a job gets from the submitting process's `PATH`: that, after `~/.pixi/bin` and `~/.local/bin`.
pub fn job_path(base: Option<&str>, home: &Path) -> String {
    // fallback: a missing PATH gets the system default, as Python os.environ.get
    let mut path: Vec<String> = base.unwrap_or("/usr/local/bin:/usr/bin:/bin").split(':').map(String::from).collect();
    for extra in [home.join(".local/bin"), home.join(".pixi/bin")] {
        let e = extra.display().to_string();
        if !path.contains(&e) {
            path.insert(0, e);
        }
    }
    path.join(":")
}

/// The environment of a new job: `base` (the submitting process's), with the thread variables, PATH additions, `JOB_ID`,
/// `JOB_PROJECT`, `HOME` and the pool hook on `PYTHONPATH`.
pub fn make_env(base: impl IntoIterator<Item = (String, String)>, id: &str, project: &str, threads: u32, home: &Path, hook: &Path, wsl_interop: bool) -> Map<String, Value> {
    let mut env: BTreeMap<String, String> = base.into_iter().collect();
    let path = job_path(env.get("PATH").map(String::as_str), home);
    env.insert("PATH".into(), path);
    for v in THREAD_VARS {
        env.insert(v.into(), threads.to_string());
    }
    env.entry("OMP_WAIT_POLICY".into()).or_insert_with(|| "PASSIVE".into());
    env.entry("KMP_BLOCKTIME".into()).or_insert_with(|| "0".into()); // Intel/LLVM OpenMP: sleep at once at barriers
    env.insert("JOB_ID".into(), id.into());
    env.insert("JOB_PROJECT".into(), project.into());
    env.insert("HOME".into(), home.display().to_string());
    let hook_s = hook.display().to_string();
    let mut pp = vec![hook_s.clone()];
    // fallback: a missing PYTHONPATH is empty
    pp.extend(env.get("PYTHONPATH").map(String::as_str).unwrap_or("").split(':').filter(|x| !x.is_empty() && *x != hook_s).map(String::from));
    env.insert("PYTHONPATH".into(), pp.join(":"));
    if wsl_interop {
        // The submitting shell's interop socket dies with it; init's lives as long as WSL does.
        env.insert("WSL_INTEROP".into(), "/run/WSL/1_interop".into());
    }
    env.into_iter().map(|(k, v)| (k, Value::String(v))).collect()
}

/// Replace the `old` hook folder (a held job registered by the Python tool) by `new` in a stored `PYTHONPATH`.
pub fn repoint_pyhook(env: &mut std::collections::HashMap<String, String>, old: &Path, new: &Path) {
    let (o, n) = (old.display().to_string(), new.display().to_string());
    if let Some(pp) = env.get("PYTHONPATH") {
        let parts: Vec<String> = pp.split(':').map(|x| if x == o { n.clone() } else { x.to_string() }).collect();
        let mut seen = Vec::new();
        for p in parts {
            if !seen.contains(&p) {
                seen.push(p);
            }
        }
        env.insert("PYTHONPATH".into(), seen.join(":"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> Vec<(String, String)> {
        vec![("PATH".into(), "/usr/bin:/bin".into()), ("SECRET_TOKEN".into(), "x".into()), ("PYTHONPATH".into(), "/a:/hook:/b".into()), ("LC_ALL".into(), "C".into())]
    }

    #[test]
    fn make_env_sets_threads_path_and_hook() {
        let e = make_env(base(), "1217-110000-ab05", "proj", 22, Path::new("/h"), Path::new("/hook"), false);
        let s = |k: &str| e[k].as_str().unwrap().to_string();
        for v in THREAD_VARS {
            assert_eq!(s(v), "22", "{v}");
        }
        assert_eq!(s("PATH"), "/h/.pixi/bin:/h/.local/bin:/usr/bin:/bin"); // Python inserts .local/bin then .pixi/bin at the front
        assert_eq!(s("OMP_WAIT_POLICY"), "PASSIVE");
        assert_eq!(s("KMP_BLOCKTIME"), "0");
        assert_eq!((s("JOB_ID").as_str(), s("JOB_PROJECT").as_str(), s("HOME").as_str()), ("1217-110000-ab05", "proj", "/h"));
        assert_eq!(s("PYTHONPATH"), "/hook:/a:/b");
        assert!(!e.contains_key("WSL_INTEROP"));
    }

    #[test]
    fn scrub_keeps_only_the_listed() {
        let e = make_env(base(), "x", "p", 4, Path::new("/h"), Path::new("/hook"), true);
        let held = scrub_env(&e);
        assert!(!held.contains_key("SECRET_TOKEN"));
        for k in ["PATH", "JOB_ID", "JOB_THREADS", "OMP_NUM_THREADS", "LC_ALL", "WSL_INTEROP", "PYTHONPATH", "HOME"] {
            assert!(held.contains_key(k), "{k}");
        }
    }

    #[test]
    fn repoint_swaps_the_old_hook() {
        let mut e: HashMap<String, String> = HashMap::from([("PYTHONPATH".into(), "/old/pyhook:/x".into())]);
        repoint_pyhook(&mut e, Path::new("/old/pyhook"), Path::new("/state/pyhook"));
        assert_eq!(e["PYTHONPATH"], "/state/pyhook:/x");
        let mut none: HashMap<String, String> = HashMap::new();
        repoint_pyhook(&mut none, Path::new("/old"), Path::new("/new"));
        assert!(none.is_empty());
    }

    #[test]
    fn pyhook_is_written_once_and_matches_python_source() {
        let st = State::new(crate::core::testutil::scratch("pyhook"));
        let d = ensure_pyhook(&st).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("sitecustomize.py")).unwrap(), SITECUSTOMIZE);
        assert!(SITECUSTOMIZE.contains("JOB_POOL_THREADS"));
        ensure_pyhook(&st).unwrap();
    }
}
