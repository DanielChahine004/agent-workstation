//! Which job a session is blocked on: `job wait X` and `job logs X -f` in a command's text, and in the running processes (job.py
//! `shell_waits`, `first_live_wait`, `wait_procs`, `wait_owners`, `resolve_wait`, `wait_unnamed`).

use super::text::is_live;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

macro_rules! rx {
    ($p:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        re(&R, $p)
    }};
}

/// Job references a shell command blocks on: `job wait X` and `job logs X -f` (X as typed), also `$J wait <full id>`.
pub fn shell_waits(cmd: &str) -> Vec<String> {
    if !cmd.contains("job") {
        return vec![];
    }
    // `(?<![\w.-])` is written as a leading group: the regex crate has no look-behind
    let mut out: Vec<String> = rx!(r#"(?:^|[^\w.-])job\s+wait\s+(?:--[\w-]+\s+)*["']?([^\s;|&)"']+)"#).captures_iter(cmd).map(|c| c[1].to_string()).collect();
    out.extend(rx!(r#"\$\{?\w+\}?\s+wait\s+(?:--[\w-]+\s+)*["']?(\d{4}-\d{6}-[0-9a-f]{4})\b"#).captures_iter(cmd).map(|c| c[1].to_string()));
    for c in rx!(r"(?:^|[^\w.-])job\s+logs\s+([^;|&\n]*)").captures_iter(cmd) {
        let toks: Vec<String> = c[1].split_whitespace().map(|t| t.trim_matches(['"', '\'']).to_string()).collect();
        if toks.iter().any(|t| t == "-f" || t == "--follow" || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('f'))) {
            if let Some(first) = toks.iter().find(|t| !t.is_empty() && !t.starts_with('-')) {
                out.push(first.clone());
            }
        }
    }
    // `for j in <id> <id> ...; do job wait $j ...`: the argument is a loop variable, so the ids listed in the command stand for it
    if out.iter().any(|w| w.starts_with('$')) {
        let mut ids: Vec<String> = vec![];
        for m in rx!(r"\b\d{4}-\d{6}-[0-9a-f]{4}\b").find_iter(cmd) {
            if !ids.contains(&m.as_str().to_string()) {
                ids.push(m.as_str().to_string());
            }
        }
        out.retain(|w| !w.starts_with('$'));
        out.extend(ids);
    }
    out
}

/// The `job wait X` references of a command's text, in order (job.py `_RE_JOBWAIT.findall`).
pub fn shell_waits_job_wait(cmd: &str) -> Vec<String> {
    rx!(r#"(?:^|[^\w.-])job\s+wait\s+(?:--[\w-]+\s+)*["']?([^\s;|&)"']+)"#).captures_iter(cmd).map(|c| c[1].to_string()).collect()
}

/// The live job a `job wait W` is waiting for: exact id, else a unique id prefix/suffix (4 or more characters), else a `--name`.
pub fn resolve_wait(w: &str, jobs: &[Value]) -> Option<String> {
    let id = |j: &Value| j.get("id").and_then(Value::as_str).unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let mut exact: Vec<&Value> = jobs.iter().filter(|j| id(j) == w).collect();
    if exact.is_empty() {
        exact = jobs.iter().filter(|j| w.chars().count() >= 4 && (id(j).starts_with(w) || id(j).ends_with(w))).collect();
        if exact.len() > 1 {
            return None;
        }
    }
    if exact.is_empty() {
        exact = jobs.iter().filter(|j| j.get("name").and_then(Value::as_str) == Some(w)).collect();
        let live: Vec<&Value> = exact.iter().copied().filter(|j| is_live(j)).collect();
        if live.len() > 1 {
            return None;
        }
        exact = if live.is_empty() { exact.last().copied().into_iter().collect() } else { live };
    }
    exact.first().filter(|j| is_live(j)).map(|j| id(j))
}

/// The one live job a background shell is blocked on right now: the first of its waits (in command order) that is still live.
pub fn first_live_wait(cmd: &str, jobs: &[Value]) -> Vec<String> {
    for w in shell_waits(cmd) {
        if let Some(j) = resolve_wait(&w, jobs) {
            return vec![j];
        }
    }
    vec![]
}

/// A background command that waits for something its text does not name (by its description, or a `job wait $x`).
pub fn wait_unnamed(title: &str, cmd: &str) -> bool {
    shell_waits(cmd).is_empty() && (rx!(r"(?i)^wait(s|ing)?\b").is_match(title) || rx!(r"(?:^|[^\w.-])job\s+wait\b|\$\{?\w+\}?\s+wait\s").is_match(cmd))
}

fn argv_of(pid: u32) -> Vec<String> {
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(b) => b.split(|c| *c == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect(),
        // fallback: Python does the same: a process that ended while it was read has no command line
        Err(_) => vec![],
    }
}

fn ppid_of(pid: u32) -> u32 {
    let stat = format!("/proc/{pid}/stat");
    // fallback: Python does the same: a process that ended while it was read has no parent
    let Some(t) = crate::core::fallback::gone(std::fs::read_to_string(&stat), "process table", std::path::Path::new(&stat)) else { return 0 };
    t.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|x| x.parse().ok()).unwrap_or(0) // fallback: an unreadable parent field counts as no parent, as Python
}

/// The job a running `job wait X` / `job logs X -f` process (its argv) blocks on, as typed. The program is this binary (`job`) or
/// the Python tool (`job.py`), within the first three words.
pub fn wait_refs(argv: &[String]) -> Vec<String> {
    let at = argv.iter().take(3).position(|x| {
        let b = Path::new(x).file_name().map(|n| n.to_string_lossy().into_owned());
        matches!(b.as_deref(), Some("job" | "job.py"))
    });
    match at {
        None => vec![],
        Some(i) => shell_waits(&format!("job {}", argv[i + 1..].join(" "))).into_iter().take(1).collect(),
    }
}

pub struct WaitProc {
    pub r#ref: String,
    /// Its ancestors, nearest first.
    pub pids: Vec<u32>,
    /// The arguments of the outermost ancestor.
    pub top: String,
}

/// The `job wait` processes running now.
pub fn wait_procs(pids: Option<Vec<u32>>, argv: &dyn Fn(u32) -> Vec<String>, ppid: &dyn Fn(u32) -> u32) -> Vec<WaitProc> {
    let all: Vec<u32> = match pids {
        Some(p) => p,
        None => match std::fs::read_dir("/proc") {
            Ok(d) => d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect(), // fallback: an entry that is not a pid is not a process
            Err(e) => {
                crate::core::fallback::used_once("proc", "waits", e, "no waiting processes");
                vec![]
            }
        },
    };
    let mut out = vec![];
    for pid in all {
        let refs = wait_refs(&argv(pid));
        let Some(r) = refs.into_iter().next() else { continue };
        let (mut chain, mut top, mut q) = (vec![], vec![], ppid(pid));
        while q > 1 && !chain.contains(&q) {
            let av = argv(q);
            if av.first().is_some_and(|f| f == "/init" || f == "/sbin/init") {
                break; // WSL's own process: wsl.exe started the one below it
            }
            chain.push(q);
            top = av;
            q = ppid(q);
        }
        out.push(WaitProc { r#ref: r, pids: chain, top: top.get(1..).map(|t| t.join(" ")).unwrap_or_default() }); // fallback: a chain that has no outer process has no arguments
    }
    out
}

/// The running `job wait` processes of this machine.
pub fn wait_procs_now() -> Vec<WaitProc> {
    wait_procs(None, &argv_of, &ppid_of)
}

fn bare(s: &str) -> String {
    rx!(r#"[\s\\"']+"#).replace_all(s, "").into_owned()
}

/// `{session id: [job refs]}`: whose each `job wait` process is. `sessions`: `(id, pid if it runs in WSL, its running commands)`. A WSL
/// session is an ancestor of the process. A Windows one started it through wsl.exe, so all that the outermost process was given is
/// in one of its running commands; unclear (two sessions match) is nobody's.
pub fn wait_owners(procs: &[WaitProc], sessions: &[(String, Option<u32>, Vec<String>)]) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for w in procs {
        let mut own: Vec<&String> = sessions.iter().filter(|(_, pid, _)| pid.is_some_and(|p| w.pids.contains(&p))).map(|(id, ..)| id).collect();
        let top = bare(&w.top);
        if own.is_empty() && top.chars().count() >= 16 {
            own = sessions.iter().filter(|(_, pid, cmds)| pid.is_none() && cmds.iter().any(|c| bare(c).contains(&top))).map(|(id, ..)| id).collect();
        }
        if own.len() == 1 {
            let e = out.entry(own[0].clone()).or_default();
            if !e.contains(&w.r#ref) {
                e.push(w.r#ref.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Expected values come from job.py's own functions (`shell_waits`, `resolve_wait`, `wait_owners`), run on these inputs.
    #[test]
    fn waits_in_command_text() {
        assert_eq!(shell_waits("job wait 0101-100000-aaa1"), ["0101-100000-aaa1"]);
        assert_eq!(shell_waits("cd x && /home/u/.local/bin/job wait --through-stall \"abcd\"; echo"), ["abcd"]);
        assert_eq!(shell_waits("xjob wait nope"), Vec::<String>::new());
        assert_eq!(shell_waits("job logs 0101-100000-aaa1 -f | tail"), ["0101-100000-aaa1"]);
        assert_eq!(shell_waits("job logs 0101-100000-aaa1"), Vec::<String>::new());
        assert_eq!(shell_waits("J=/x/job; $J wait 0101-100000-aaa1"), ["0101-100000-aaa1"]);
        assert_eq!(shell_waits("for j in 0101-100000-aaa1 0101-100001-bbb2; do job wait $j; done"), ["0101-100000-aaa1", "0101-100001-bbb2"]);
    }

    #[test]
    fn resolve_like_find() {
        let jobs = vec![
            json!({"id": "0101-100000-aaa1", "state": "running", "name": "fit"}),
            json!({"id": "0101-100001-bbb2", "state": "done", "name": "old"}),
            json!({"id": "0101-100002-aaa1", "state": "queued", "name": "fit"}),
        ];
        assert_eq!(resolve_wait("0101-100000-aaa1", &jobs).as_deref(), Some("0101-100000-aaa1"));
        assert_eq!(resolve_wait("bbb2", &jobs), None); // finished
        assert_eq!(resolve_wait("aaa1", &jobs), None); // two ids end this way
        assert_eq!(resolve_wait("fit", &jobs), None); // two live jobs of that name
        assert_eq!(resolve_wait("0101-100002", &jobs).as_deref(), Some("0101-100002-aaa1"));
    }

    #[test]
    fn owners_by_ancestor_and_by_command_text() {
        let procs = vec![WaitProc { r#ref: "abcd".into(), pids: vec![50, 40], top: "-lc job wait abcd job wait abcd".into() }];
        let ses = vec![("s1".to_string(), Some(40), vec![]), ("s2".to_string(), None, vec!["x".to_string()])];
        assert_eq!(wait_owners(&procs, &ses)["s1"], ["abcd"]);
        let procs = vec![WaitProc { r#ref: "abcd".into(), pids: vec![50], top: "-lc job wait abcd job wait abcd".into() }];
        let ses = vec![("w1".to_string(), None, vec!["bash -lc 'job wait abcd job wait abcd'".to_string()]), ("w2".to_string(), None, vec![])];
        assert_eq!(wait_owners(&procs, &ses)["w1"], ["abcd"]);
        let both = vec![("w1".to_string(), None, vec!["job wait abcd job wait abcd -lc".to_string()]), ("w2".to_string(), None, vec!["job wait abcd job wait abcd -lc".to_string()])];
        assert!(wait_owners(&procs, &both).is_empty()); // two sessions fit: nobody's
    }

    #[test]
    fn wait_process_refs() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(wait_refs(&v(&["/usr/bin/python3", "/x/job.py", "wait", "abcd"])), ["abcd"]);
        assert_eq!(wait_refs(&v(&["/x/bin/job", "wait", "abcd"])), ["abcd"]);
        assert!(wait_refs(&v(&["/x/bin/job", "ls"])).is_empty());
        assert!(wait_refs(&v(&["/x/bin/other", "wait", "abcd"])).is_empty());
    }
}
