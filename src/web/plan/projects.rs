//! Project names for the usage breakdown (job.py `projects_in`, `work_projects`, `main_project`, `project_label`, `session_homes`):
//! which project a path or command belongs to, a worktree counting for its main project, a project's plain label, and which sessions own
//! a heading of which project's `correspondence.md`.

use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const ACRONYMS: [&str; 20] = ["pet", "gpu", "cpu", "rf", "mri", "ct", "dna", "rna", "api", "ui", "ml", "ai", "pdf", "cli", "mcp", "css", "html", "sql", "qa", "vm"];
/// A session's `correspondence.md` is read up to this size (job.py `DOC_MAX`); a larger file owns no heading here.
const DOC_MAX: u64 = 200_000;
/// A folder listing is kept this long.
const HOMES_TTL_S: f64 = 60.0;

const PNAME: &str = r#"([^/\s"'`;|&)<>,*?]+)"#;

/// `{session id: [project]}` and the `(path, cause)` of each folder that could not be read.
pub type Homes = (HashMap<String, Vec<String>>, Vec<(String, String)>);

/// The session homes and when they were read.
type HomesKept = (f64, HashMap<String, Vec<String>>, Vec<(String, String)>);

pub struct Projects {
    /// Project folders (`project_roots`); the first is Python's `~/Code`.
    code: Vec<PathBuf>,
    opt: PathBuf,
    win_code: Option<PathBuf>,
    win_re: Regex,
    lnx_re: Regex,
    note_re: Regex,
    homes: std::sync::Mutex<Option<HomesKept>>,
}

impl Projects {
    /// `home` is the user's home folder as it appears in the paths of commands.
    pub fn new(code: Vec<PathBuf>, opt: PathBuf, win_code: Option<PathBuf>, home: &Path) -> Projects {
        static WIN_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        static NOTE_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        Projects {
            code,
            opt,
            win_code,
            // the Windows user folder is any user's: no machine name in the pattern (Python names `h`)
            win_re: WIN_RE.get_or_init(|| Regex::new(&format!(r"(?i)(?:[a-z]:|/mnt/[a-z]|/[a-z])/Users/[^/\s]+/(Code|Desktop)/{PNAME}")).expect("pattern is valid")).clone(),
            // compiles-each-call: the pattern holds this caller's home folder
            lnx_re: Regex::new(&format!(r"(?:{}|~|\$HOME|\$\{{HOME\}})/(Code|opt)/{PNAME}", regex::escape(&home.display().to_string()))).expect("pattern is valid"),
            note_re: NOTE_RE.get_or_init(|| Regex::new(r"(?i)correspondence\.md|(?:^|/)(?:plan|\.claude|scratch|scratchpad|tmp|temp)(?:/|$)").expect("pattern is valid")).clone(),
            homes: std::sync::Mutex::new(None),
        }
    }

    /// Project names found in a path or shell command (Code/<p>, Desktop/<p>, opt/<p>), in order of appearance.
    pub fn projects_in(&self, text: &str) -> Vec<String> {
        let s = text.replace('\\', "/");
        let mut found: Vec<(usize, String)> = vec![];
        for m in self.win_re.captures_iter(&s) {
            let p = m[2].trim_end_matches('.');
            if !p.is_empty() {
                found.push((m.get(0).expect("whole match").start(), if m[1].eq_ignore_ascii_case("code") { p.to_string() } else { format!("Desktop/{p}") }));
            }
        }
        for m in self.lnx_re.captures_iter(&s) {
            let p = m[2].trim_end_matches('.');
            if !p.is_empty() {
                found.push((m.get(0).expect("whole match").start(), if &m[1] == "Code" { p.to_string() } else { format!("opt/{p}") }));
            }
        }
        found.sort();
        found.into_iter().map(|(_, p)| p).collect()
    }

    /// `projects_in` of the words of `text` that are no plan notes: a word naming a correspondence.md, a plan/ .claude/ scratch/ tmp/ Temp/
    /// folder is not work on the project.
    pub fn work_projects(&self, text: &str) -> Vec<String> {
        if !text.contains(['/', '\\', '~', '$']) {
            return vec![];
        }
        let s = text.replace('\\', "/");
        let kept: Vec<&str> = s.split(super::util::py_space).filter(|w| !w.is_empty() && !self.note_re.is_match(w)).collect();
        self.projects_in(&kept.join(" ")).into_iter().filter(|p| !p.starts_with('$') && !p.contains('*')).collect()
    }

    fn code_dir(&self, name: &str) -> Option<PathBuf> {
        self.code.iter().map(|c| c.join(name)).find(|p| p.exists())
    }

    /// A Git worktree's project name -> the main checkout's project name, in the same form (`alpha_bench` -> `alpha_main`). A folder
    /// whose `.git` is a regular file with a `gitdir: <main>/.git/worktrees/<x>` line is a worktree; anything else comes back unchanged.
    /// An unreadable `.git` file is named in the second part of the answer, and the others still count.
    pub fn main_project(&self, name: &str) -> Result<String, String> {
        if name.is_empty() {
            return Ok(String::new());
        }
        let mut n = name.replace('\\', "/").trim_end_matches('/').to_string();
        for (base, pre) in self.code.iter().map(|c| (c.clone(), "")).chain([(self.opt.clone(), "opt/")]) {
            let b = format!("{}/", base.display());
            if let Some(rest) = n.strip_prefix(&b) {
                n = format!("{pre}{rest}");
                break;
            }
        }
        let parts: Vec<&str> = n.trim_matches('/').split('/').collect();
        let folder = match parts.as_slice() {
            [one] => match self.code_dir(one) {
                Some(d) => d,
                None => self.opt.join(one),
            },
            ["opt", two] => self.opt.join(two),
            _ => return Ok(name.to_string()),
        };
        let gitfile = folder.join(".git");
        match std::fs::symlink_metadata(&gitfile) {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Ok(name.to_string()),
            // fallback: a name that is a file, not a folder (`CLAUDE.md` in the code root) has no `.git` inside it, as Python's isfile() says
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(name.to_string()),
            Err(e) => return Err(format!("cannot stat {}: {e}", gitfile.display())),
        }
        let raw = std::fs::read(&gitfile).map_err(|e| format!("cannot read {}: {e}", gitfile.display()))?;
        let text = String::from_utf8_lossy(&raw[..raw.len().min(2000)]).trim().to_string();
        static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r"^gitdir:\s*(.+?)\s*$").expect("pattern is valid"));
        let Some(m) = re.captures(&text) else { return Ok(name.to_string()) };
        let gd = m[1].to_string();
        let Some(i) = gd.find("/.git/worktrees/").filter(|i| *i > 0) else { return Ok(name.to_string()) };
        let main = Path::new(&gd[..i]);
        let (parent, leaf) = (main.parent(), main.file_name().map(|f| f.to_string_lossy().into_owned()));
        if let (Some(p), Some(l)) = (parent, leaf) {
            if self.code.iter().any(|c| c == p) {
                return Ok(l);
            }
            if p == self.opt {
                return Ok(format!("opt/{l}"));
            }
        }
        Ok(name.to_string())
    }

    /// `alpha_main` -> `Alpha main`, `paper-explainer-videos` -> `Paper explainer videos`: a small table of known projects,
    /// else separators become spaces, sentence case, and all-caps 2-4 letter words, known acronyms and letter+digit codes stay upper case.
    pub fn project_label(&self, name: &str) -> Result<Option<String>, String> {
        if name.is_empty() {
            return Ok(None);
        }
        let n = self.main_project(name.trim().replace('\\', "/").trim_end_matches('/'))?;
        let last = n.rsplit('/').next().expect("a split has a last piece");
        if let Some(l) = crate::web::labels::known_label(&n, last) {
            return Ok(Some(l));
        }
        static CAPS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let caps = CAPS.get_or_init(|| Regex::new(r"^[A-Z]{2,4}$").expect("pattern is valid"));
        static CODE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let code = CODE.get_or_init(|| Regex::new(r"^[A-Za-z]{1,2}[0-9]+$").expect("pattern is valid"));
        static BETWEEN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let mut out: Vec<String> = BETWEEN
            .get_or_init(|| Regex::new(r"[_\-\s.]+").expect("pattern is valid"))
            .split(last)
            .filter(|t| !t.is_empty())
            .map(|t| if caps.is_match(t) || ACRONYMS.contains(&t.to_lowercase().as_str()) || code.is_match(t) { t.to_uppercase() } else { t.to_string() })
            .collect();
        if out.is_empty() {
            return Ok(None);
        }
        if out[0] == out[0].to_lowercase() {
            let mut cs = out[0].chars();
            let first = cs.next().expect("a word is not empty").to_uppercase().to_string();
            out[0] = first + cs.as_str();
        }
        Ok(Some(out.join(" ")))
    }

    /// `{session id: [project]}`: the projects whose `correspondence.md` has a heading owned by that session (`<!-- session: id -->`
    /// directly under it). A project folder is any folder of the project roots; a folder of `opt` with a `.git` folder and a
    /// `correspondence.md` counts as `opt/<name>`, a folder of the Windows side with one counts under its own name; a folder whose `.git`
    /// is a file is a worktree and has no plan of its own. Kept for a minute. A folder that cannot be read is named in the second part of the answer, and the others still count.
    pub fn session_homes(&self, now: f64) -> Homes {
        let mut c = self.homes.lock().expect("homes lock");
        if let Some((t, m, sk)) = c.as_ref() {
            if now - t < HOMES_TTL_S {
                return (m.clone(), sk.clone());
            }
        }
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        // (path, cause) of each root or project folder that could not be read: the others still count, and the answer names these
        let mut skipped: Vec<(String, String)> = vec![];
        let mut taken: Vec<String> = vec![]; // names of the project roots: a name there wins a clash with an opt or Windows-side name
        let mut scan = |root: &Path, key: &dyn Fn(&str) -> String, need_git_dir: bool, is_project_root: bool| {
            let rd = match std::fs::read_dir(root) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return, // the root need not exist on this machine
                Err(e) => {
                    skipped.push((root.display().to_string(), format!("cannot list {}: {e}", root.display())));
                    return;
                }
            };
            let mut names: Vec<String> = vec![];
            for e in rd {
                match e {
                    Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
                    Err(e) => skipped.push((root.display().to_string(), format!("cannot list {}: {e}", root.display()))),
                }
            }
            names.sort();
            for name in names {
                if name.starts_with('.') || taken.contains(&name) {
                    continue;
                }
                if is_project_root {
                    taken.push(name.clone());
                }
                let dir = root.join(&name);
                match Self::homes_of(&dir, need_git_dir) {
                    Ok(ids) => {
                        for sid in ids {
                            let v = out.entry(sid).or_default();
                            let k = key(&name);
                            if !v.contains(&k) {
                                v.push(k);
                            }
                        }
                    }
                    Err(e) => skipped.push((dir.display().to_string(), e)),
                }
            }
        };
        for root in &self.code {
            scan(root, &|n| n.to_string(), false, true);
        }
        scan(&self.opt, &|n| format!("opt/{n}"), true, false);
        if let Some(w) = &self.win_code {
            scan(w, &|n| n.to_string(), false, false);
        }
        *c = Some((now, out.clone(), skipped.clone()));
        (out, skipped)
    }

    /// The session ids that own a heading of this project folder's `correspondence.md`; none for a folder with no plan of its own.
    fn homes_of(dir: &Path, need_git_dir: bool) -> Result<Vec<String>, String> {
        let git = std::fs::symlink_metadata(dir.join(".git"));
        let is_worktree = match &git {
            Ok(m) => m.is_file(),
            // fallback: no `.git`, or the path is a file and not a folder: not a worktree (the folder check below then skips a file)
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => false,
            Err(e) => return Err(format!("cannot stat {}: {e}", dir.join(".git").display())),
        };
        let is_dir = std::fs::symlink_metadata(dir).map_err(|e| format!("cannot stat {}: {e}", dir.display()))?.is_dir();
        if !is_dir || is_worktree || (need_git_dir && !git.is_ok_and(|m| m.is_dir())) {
            return Ok(vec![]);
        }
        let md = dir.join("correspondence.md");
        let meta = match std::fs::symlink_metadata(&md) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(format!("cannot stat {}: {e}", md.display())),
        };
        if !meta.is_file() || meta.len() > DOC_MAX {
            return Ok(vec![]);
        }
        let raw = std::fs::read(&md).map_err(|e| format!("cannot read {}: {e}", md.display()))?;
        // a file that is not UTF-8 text, or holds a NUL, owns no heading (Python's DocError), and its cause is served in `skipped`
        match String::from_utf8(raw) {
            Ok(t) if t.contains('\0') => Err(format!("{} holds a NUL byte, so it is not read as text", md.display())),
            Ok(t) => Ok(doc_session_ids(&t)),
            Err(e) => Err(format!("{} is not UTF-8 text: {e}", md.display())),
        }
    }
}

/// The session ids that own a heading of this correspondence.md (`<!-- session: id -->` directly under a heading), in order.
pub fn doc_session_ids(text: &str) -> Vec<String> {
    let t = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = t.split('\n').collect();
    static SES: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static HEAD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let ses = SES.get_or_init(|| Regex::new(r"^<!--\s*session:\s*([\w-]{1,64})\s*-->\s*$").expect("pattern is valid"));
    let head = HEAD.get_or_init(|| Regex::new(r"^#{1,6}\s+").expect("pattern is valid"));
    let mut out: Vec<String> = vec![];
    for (i, l) in lines.iter().enumerate().skip(1) {
        if let Some(m) = ses.captures(l) {
            if head.is_match(lines[i - 1]) && !out.contains(&m[1].to_string()) {
                out.push(m[1].to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, reference_home};
    use super::*;

    fn kit(name: &str) -> (Projects, PathBuf) {
        let d = crate::core::testutil::scratch(&format!("plan-projects-{name}"));
        let p = Projects::new(vec![d.join("Code")], d.join("opt"), None, &reference_home());
        (p, d)
    }

    #[test]
    fn a_file_in_the_code_root_is_no_project_and_no_error() {
        // 19 Dec: `~/Code/CLAUDE.md` named in a session's log made the whole usage breakdown fail with "cannot stat .../CLAUDE.md/.git"
        let (p, d) = kit("file-in-root");
        std::fs::create_dir_all(d.join("Code")).unwrap();
        std::fs::write(d.join("Code/CLAUDE.md"), "rules\n").unwrap();
        assert_eq!(p.main_project("CLAUDE.md"), Ok("CLAUDE.md".to_string()));
        let (_, skipped) = p.session_homes(1000.0);
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    #[test]
    fn a_plan_that_is_not_utf8_text_is_named_in_skipped() {
        // stage 6 fix 4 (review item 12): `homes_skipped` named two bad projects and not the non-UTF-8 one
        let (p, d) = kit("not-utf8");
        std::fs::create_dir_all(d.join("Code/beta")).unwrap();
        std::fs::write(d.join("Code/beta/correspondence.md"), b"# T\n\n## S\n<!-- session: s1 -->\n\xff\xfe\n").unwrap();
        std::fs::create_dir_all(d.join("Code/ok")).unwrap();
        std::fs::write(d.join("Code/ok/correspondence.md"), "# T\n\n## S\n<!-- session: s2 -->\n").unwrap();
        let (homes, skipped) = p.session_homes(1000.0);
        assert_eq!(homes["s2"], ["ok"], "the good plan is still read");
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0].0.ends_with("Code/beta") && skipped[0].1.contains("not UTF-8"), "{skipped:?}");
    }

    #[test]
    fn names_in_commands_equal_the_python_reference() {
        let (p, _) = kit("work");
        for row in load("work_projects.json").as_array().unwrap() {
            let want: Vec<String> = row[1].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            assert_eq!(p.work_projects(row[0].as_str().unwrap()), want, "{}", row[0]);
        }
    }

    #[test]
    fn labels_equal_the_python_reference() {
        let (p, _) = kit("labels");
        // Python's hand-written table is configuration here (`[project_labels]`): a name the table holds takes its label from the config,
        // so only the names outside the table are compared to Python's answer
        let table = load("project_label_table.json");
        let table = table.as_object().unwrap();
        let mut compared = 0;
        for row in load("project_labels.json").as_array().unwrap() {
            let name = row[0].as_str().unwrap();
            if table.contains_key(name) || table.contains_key(name.rsplit('/').next().unwrap()) {
                continue;
            }
            assert_eq!(p.project_label(name).unwrap().as_deref(), row[1].as_str(), "{}", row[0]);
            compared += 1;
        }
        assert!(compared >= 8, "{compared}");
    }

    #[test]
    fn a_worktree_counts_for_its_main_project() {
        let (p, d) = kit("worktree");
        std::fs::create_dir_all(d.join("Code/main_proj/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(d.join("Code/wt_proj")).unwrap();
        std::fs::write(d.join("Code/wt_proj/.git"), format!("gitdir: {}/Code/main_proj/.git/worktrees/wt\n", d.display())).unwrap();
        std::fs::create_dir_all(d.join("opt/jobs-plan")).unwrap();
        std::fs::write(d.join("opt/jobs-plan/.git"), format!("gitdir: {}/opt/jobs/.git/worktrees/x\n", d.display())).unwrap();
        // the same cases as job.py's own: a worktree name, a full path to it, an opt worktree, a normal folder, an unknown name
        assert_eq!(p.main_project("wt_proj").unwrap(), "main_proj");
        assert_eq!(p.main_project(&format!("{}/Code/wt_proj/", d.display())).unwrap(), "main_proj");
        assert_eq!(p.main_project("opt/jobs-plan").unwrap(), "opt/jobs");
        assert_eq!(p.main_project("main_proj").unwrap(), "main_proj");
        assert_eq!(p.main_project("nowhere").unwrap(), "nowhere");
        assert_eq!(p.main_project("a/b/c").unwrap(), "a/b/c");
        assert_eq!(p.project_label("wt_proj").unwrap().as_deref(), Some("Main proj"));
        std::fs::write(d.join("Code/wt_proj/.git"), "gitdir: nothing useful\n").unwrap();
        assert_eq!(p.main_project("wt_proj").unwrap(), "wt_proj");
    }

    #[test]
    fn session_ids_equal_the_python_reference() {
        for row in load("doc_session_ids.json").as_array().unwrap() {
            let mut got = doc_session_ids(row[0].as_str().unwrap());
            got.sort();
            let want: Vec<String> = row[1].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            assert_eq!(got, want, "{:?}", row[0]);
        }
    }

    #[test]
    fn homes_come_from_the_headings_of_project_plans() {
        let (p, d) = kit("homes");
        let w = |path: &str, text: &str| {
            std::fs::create_dir_all(d.join(path).parent().unwrap()).unwrap();
            std::fs::write(d.join(path), text).unwrap();
        };
        w("Code/alpha/correspondence.md", "# A\n<!-- session: s1 -->\n## B\n<!-- session: s2 -->\n");
        w("Code/beta/correspondence.md", "# B\n<!-- session: s1 -->\n");
        w("Code/wt/correspondence.md", "# W\n<!-- session: s9 -->\n");
        w("Code/wt/.git", "gitdir: x\n");
        w("Code/binary/correspondence.md", "# \u{0}\n<!-- session: s8 -->\n");
        std::fs::create_dir_all(d.join("opt/tool/.git")).unwrap();
        w("opt/tool/correspondence.md", "# T\n<!-- session: s2 -->\n");
        w("opt/nogit/correspondence.md", "# T\n<!-- session: s7 -->\n");
        let h = p.session_homes(1000.0).0;
        assert_eq!(h["s1"], ["alpha", "beta"]);
        assert_eq!(h["s2"], ["alpha", "opt/tool"]);
        assert!(!h.contains_key("s9") && !h.contains_key("s7") && !h.contains_key("s8"), "{h:?}");
        w("Code/gamma/correspondence.md", "# G\n<!-- session: s3 -->\n");
        assert!(!p.session_homes(1030.0).0.contains_key("s3"), "kept for a minute");
        assert!(p.session_homes(1061.0).0.contains_key("s3"));
    }

    #[test]
    fn a_project_folder_that_cannot_be_read_is_named_and_the_other_projects_keep_their_homes() {
        // stage 5 merge review 2: one folder with no permission blanked the whole usage breakdown
        use std::os::unix::fs::PermissionsExt;
        let (p, d) = kit("homes-bad");
        let w = |path: &str, text: &str| {
            std::fs::create_dir_all(d.join(path).parent().unwrap()).unwrap();
            std::fs::write(d.join(path), text).unwrap();
        };
        w("Code/good1/correspondence.md", "# A\n<!-- session: s1 -->\n");
        w("Code/good2/correspondence.md", "# B\n<!-- session: s2 -->\n");
        w("Code/baddirperm/correspondence.md", "# C\n<!-- session: s3 -->\n");
        std::fs::set_permissions(d.join("Code/baddirperm"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let (h, skipped) = p.session_homes(1000.0);
        std::fs::set_permissions(d.join("Code/baddirperm"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(h["s1"], ["good1"]);
        assert_eq!(h["s2"], ["good2"]);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0].0.ends_with("Code/baddirperm") && skipped[0].1.contains("Permission denied"), "{skipped:?}");
    }
}
