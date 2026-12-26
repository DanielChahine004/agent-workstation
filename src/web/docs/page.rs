//! The project page: the objective of a project folder (its CLAUDE.md), the page file `plan/page.json`, and the JSON of
//! `GET /api/project-page` (job.py `_read_objective`, `objective_resolve`, `page_measures`, `page_read`, `page_view`).

use super::chat::session_name;
use super::files::read_regular;
use super::text::{doc_type, ext_of};
use super::util::{is_printable, py_repr_value, quote_all};
use crate::core::Error;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

const STATUSES: [&str; 5] = ["done", "now", "next", "later", "dropped"];
const KEYS: [&str; 5] = ["large", "measure_names", "roadmap", "results", "side"];
const ROADMAP_MAX: usize = 9;
const NOW_MAX: usize = 3;
const TITLE_MAX: usize = 40;
const NOTE_MAX: usize = 70;
const CAPTION_WORDS: usize = 25;
const MEASURE_NAME_MAX: usize = 40;
const PAGE_MAX: usize = 1 << 20;

/// The "## Objective" section of `folder/CLAUDE.md` as `{objective, constraints, measures, done, non_goals}` (missing lines ""), or
/// None when there is no file, no section or no non-empty Objective line.
pub fn read_objective(folder: &Path) -> Result<Option<Map<String, Value>>, Error> {
    let p = folder.join("CLAUDE.md");
    let raw = match std::fs::File::open(&p) {
        Ok(f) => {
            use std::io::Read;
            let mut buf = vec![];
            f.take(65536).read_to_end(&mut buf).map_err(|e| Error::io("read", &p, e))?;
            buf
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("read", &p, e)),
    };
    let text = String::from_utf8_lossy(&raw);
    let mut res: BTreeMap<&str, String> = ["objective", "constraints", "measures", "done", "non_goals"].iter().map(|k| (*k, String::new())).collect();
    let mut inside = false;
    for line in crate::run::reason::splitlines(&text) {
        if rx!(r"^##\s").is_match(line) {
            if inside {
                break;
            }
            inside = rx!(r"^(?i:##\s+objective\s*)$").is_match(line);
            continue;
        }
        if !inside {
            continue;
        }
        let Some(m) = rx!(r"^(?i:(?:[-*]\s+)?(?:\*\*|__)?(objective|constraints|measures|done|non[- ]?goals)(?:\*\*|__)?\s*:\s*(?:\*\*|__)?\s*(.*?)\s*)$").captures(line.trim()) else { continue };
        let k = m[1].to_lowercase().replace(' ', "-").replace("nongoals", "non-goals");
        let k = if k == "non-goals" { "non_goals" } else { k.as_str() };
        let slot = res.get_mut(k).expect("the pattern admits these five words");
        if slot.is_empty() {
            *slot = rx!(r"(\*\*|__)$").replace(&m[2], "").trim().to_string();
        }
    }
    if res["objective"].is_empty() {
        return Ok(None);
    }
    let mut out = Map::new();
    for k in ["objective", "constraints", "measures", "done", "non_goals"] {
        out.insert(k.into(), json!(res[k]));
    }
    Ok(Some(out))
}

/// `(objective, problem)` of a project folder. An Objective line that begins with "see" and names, in backticks, a sibling folder with
/// its own Objective takes that folder's five lines plus `objective_from`; one hop only.
pub fn objective_resolve(folder: &Path) -> Result<(Option<Map<String, Value>>, String), Error> {
    let Some(own) = read_objective(folder)? else { return Ok((None, String::new())) };
    let text = own["objective"].as_str().expect("objective is text").to_string();
    if !rx!(r"^(?i:see)\b").is_match(&text) {
        return Ok((Some(own), String::new()));
    }
    let names: Vec<String> = rx!(r"`([^`]+)`").captures_iter(&text).map(|c| c[1].trim().to_string()).filter(|n| rx!(r"^[\w][\w.-]*$").is_match(n) && !n.to_lowercase().ends_with(".md")).collect();
    let Some(name) = names.first() else { return Ok((None, "pointer names no folder in backticks".into())) };
    let abs = std::path::absolute(folder).map_err(|e| Error::io("resolve", folder, e))?;
    // fallback: a folder with no last part has an empty name, as Python
    let base = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Ok((None, format!("pointer target `{name}` is not a sibling folder name")));
    }
    if *name == base {
        return Ok((None, "pointer points to its own folder".into()));
    }
    let parent = abs.parent().ok_or_else(|| Error::Other(format!("{} has no parent folder", abs.display())))?;
    let Some(mut tgt) = read_objective(&parent.join(name))? else { return Ok((None, format!("pointer target `{name}` has no Objective"))) };
    if rx!(r"^(?i:see)\b").is_match(tgt["objective"].as_str().expect("objective is text")) {
        return Ok((None, format!("pointer target `{name}` is itself a pointer (one hop only)")));
    }
    tgt.insert("objective_from".into(), json!(name));
    Ok((Some(tgt), String::new()))
}

/// The numbered measures of `folder/CLAUDE.md`: its `Measures:` line split on `;` outside brackets.
pub fn page_measures(obj: Option<&Map<String, Value>>) -> Vec<String> {
    let line = obj.and_then(|o| o.get("measures")).and_then(Value::as_str).unwrap_or(""); // fallback: no objective means no measures, as Python
    let (mut out, mut depth, mut cur) = (vec![], 0i32, String::new());
    for c in line.chars() {
        depth += i32::from("([".contains(c)) - i32::from(")]".contains(c));
        if c == ';' && depth <= 0 {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out.iter().map(|m| m.trim().trim_end_matches('.').trim().to_string()).filter(|m| !m.is_empty()).collect()
}

/// A measure's name for the page when `plan/page.json` gives none: its sentence without bracketed parts, first letter capitalised.
pub fn page_measure_name(m: &str) -> String {
    let stripped = rx!(r"\s*(\([^()]*\)|\[[^\[\]]*\])").replace_all(m, "");
    let words = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = if words.is_empty() { m.to_string() } else { words };
    // the first word character, upper case, after any leading non-word characters
    match rx!(r"^(\W*)(\w)").captures(&n) {
        Some(c) => format!("{}{}{}", &c[1], c[2].to_uppercase(), &n[c[0].len()..]),
        None => n,
    }
}

/// `(file name inside plan/, problem)` of a figure path like `plan/x.png`: a plain image directly in plan/, not a link.
fn page_figure(folder: &Path, fig: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(fig) = fig.and_then(Value::as_str).filter(|f| !f.is_empty()) else { return (None, Some("has no figure".into())) };
    let f = fig.strip_prefix("plan/");
    let ext = f.map(ext_of).unwrap_or_default(); // fallback: a path outside plan/ has no extension to look at, and is refused below
    let Some(f) = f.filter(|f| !f.is_empty() && !f.contains('/') && !f.starts_with('.') && is_printable(f) && doc_type(&ext).is_some() && ext != ".html" && ext != ".svg") else {
        return (None, Some(format!("figure {fig} is not an image directly in plan/")));
    };
    match std::fs::symlink_metadata(folder.join("plan").join(f)) {
        Ok(m) if m.is_file() => (Some(f.to_string()), None),
        Ok(_) => (None, Some(format!("figure {fig} is not a plain file"))),
        // fallback: a figure that cannot be looked at is reported as not there, as Python
        Err(_) => (None, Some(format!("figure {fig} does not exist"))),
    }
}

pub struct PageRead {
    pub has_page: bool,
    pub t: Option<f64>,
    pub large: String,
    pub measure_names: Option<Vec<String>>,
    pub roadmap: Vec<Value>,
    pub results: Vec<(Value, Option<String>)>,
    pub side: Vec<(Value, Option<String>)>,
    pub problems: Vec<String>,
}

fn is_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

/// The project page file `folder/plan/page.json`. Items over a limit are kept and named in `problems` (plain sentences). Each result
/// and side item also has its figure file name (inside plan/, or None).
pub fn page_read(folder: &Path, obj: Option<&Map<String, Value>>) -> Result<PageRead, Error> {
    let mut out = PageRead { has_page: false, t: None, large: "roadmap".into(), measure_names: None, roadmap: vec![], results: vec![], side: vec![], problems: vec![] };
    let p = folder.join("plan").join("page.json");
    let md = match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(out),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Error::io("stat", &p, e)),
    };
    use std::os::unix::fs::MetadataExt;
    out.has_page = true;
    out.t = Some(md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9);
    let data: Result<Value, String> = match read_regular(&p, PAGE_MAX) {
        Ok((Some(raw), _)) => serde_json::from_slice(&raw).map_err(|_| "The page file is not valid JSON.".to_string()),
        Ok((None, _)) => Err("The page file is too big.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData || e.kind() == std::io::ErrorKind::NotFound => Err("The page file is not valid JSON.".into()),
        Err(e) => return Err(Error::io("read", &p, e)),
    };
    let pr = &mut out.problems;
    let data = match data {
        Ok(Value::Object(d)) => d,
        Ok(_) => {
            pr.push("The page file must hold one JSON object.".into());
            return Ok(out);
        }
        Err(m) => {
            pr.push(m);
            return Ok(out);
        }
    };
    let nm = page_measures(obj).len();
    let mut unknown: Vec<&String> = data.keys().filter(|k| !KEYS.contains(&k.as_str())).collect();
    unknown.sort();
    for k in unknown {
        pr.push(format!("Unknown key \"{k}\" in the page file."));
    }
    match data.get("large") {
        None => {}
        Some(Value::String(s)) if s == "roadmap" || s == "results" => out.large = s.clone(),
        Some(_) => pr.push("\"large\" must be \"roadmap\" or \"results\".".into()),
    }
    if let Some(names) = data.get("measure_names").filter(|v| !v.is_null()) {
        let list: Option<Vec<&str>> = names.as_array().and_then(|a| a.iter().map(|x| x.as_str().filter(|s| !s.trim().is_empty())).collect());
        match list {
            None => pr.push("\"measure_names\" must be a list of short texts.".into()),
            Some(l) if l.len() != nm => pr.push(format!("\"measure_names\" must give one name per measure ({nm}); it gives {}.", l.len())),
            Some(l) => {
                for (n, x) in l.iter().enumerate() {
                    if x.chars().count() > MEASURE_NAME_MAX {
                        pr.push(format!("Measure name {} is over {MEASURE_NAME_MAX} characters.", n + 1));
                    }
                }
                out.measure_names = Some(l.iter().map(|x| x.trim().to_string()).collect());
            }
        }
    }
    fn text(pr: &mut Vec<String>, it: &Map<String, Value>, k: &str, wh: &str, limit: Option<(usize, bool)>) -> String {
        match it.get(k) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(v)) => {
                if let Some((lim, words)) = limit {
                    let n = if words { v.split_whitespace().count() } else { v.chars().count() };
                    if n > lim {
                        pr.push(format!("{wh}: \"{k}\" is over {lim} {}.", if words { "words" } else { "characters" }));
                    }
                }
                v.clone()
            }
            Some(_) => {
                pr.push(format!("{wh}: \"{k}\" must be text."));
                String::new()
            }
        }
    }
    fn measure(pr: &mut Vec<String>, it: &Map<String, Value>, wh: &str, nm: usize) -> Option<i64> {
        let m = it.get("measure").filter(|m| !m.is_null())?;
        match m.as_i64().filter(|_| is_int(m)).filter(|n| (1..=nm as i64).contains(n)) {
            Some(n) => Some(n),
            None => {
                pr.push(format!("{wh}: measure {} is not one of the {nm} measures.", py_repr_value(m)));
                None
            }
        }
    }
    /// The list under `key`, or none with the sentence that says it is not a list.
    fn items<'a>(pr: &mut Vec<String>, data: &'a Map<String, Value>, key: &str) -> &'a [Value] {
        match data.get(key) {
            None => &[],
            Some(Value::Array(a)) => a,
            Some(_) => {
                pr.push(format!("\"{key}\" must be a list."));
                &[]
            }
        }
    }
    /// One item with the sentence that names it; an item that is no object, and the unknown keys of one, are reported when it is reached.
    fn prep<'a>(pr: &mut Vec<String>, key: &str, n: usize, v: &'a Value, allowed: &[&str]) -> Option<(&'a Map<String, Value>, String)> {
        let Value::Object(it) = v else {
            pr.push(format!("{key} item {n} must be an object."));
            return None;
        };
        let t = it.get("title").and_then(Value::as_str).unwrap_or(""); // fallback: an item with no text title is named by its number only, as Python
        let wh = format!("{key} item {n}{}", if t.is_empty() { String::new() } else { format!(" ({})", t.chars().take(40).collect::<String>()) });
        let mut unk: Vec<&String> = it.keys().filter(|k| !allowed.contains(&k.as_str())).collect();
        unk.sort();
        for k in unk {
            pr.push(format!("{wh}: unknown key \"{k}\"."));
        }
        Some((it, wh))
    }
    for (n, v) in items(pr, &data, "roadmap").iter().enumerate() {
        let Some((it, wh)) = prep(pr, "roadmap", n + 1, v, &["id", "title", "status", "measure", "note", "date"]) else { continue };
        let st = it.get("status");
        let ok = st.and_then(Value::as_str).filter(|s| STATUSES.contains(s));
        if ok.is_none() {
            // fallback: a missing status reads as None, as Python repr
            pr.push(format!("{wh}: status {} is not one of {}.", st.map_or("None".to_string(), py_repr_value), STATUSES.join(", ")));
        }
        let id = text(pr, it, "id", &wh, None);
        let title = text(pr, it, "title", &wh, Some((TITLE_MAX, false)));
        let m = measure(pr, it, &wh, nm);
        let note = text(pr, it, "note", &wh, Some((NOTE_MAX, false)));
        let date = text(pr, it, "date", &wh, None);
        // fallback: an item with an unknown status shows as later and is named in problems, as Python
        out.roadmap.push(json!({"id": id, "title": title, "status": ok.unwrap_or("later"), "measure": m, "note": note, "date": date}));
    }
    let live = out.roadmap.iter().filter(|r| r["status"] != "dropped").count();
    if live > ROADMAP_MAX {
        pr.push(format!("The roadmap has {live} items that are not dropped; the limit is {ROADMAP_MAX}."));
    }
    let nnow = out.roadmap.iter().filter(|r| r["status"] != "dropped" && r["status"] == "now").count();
    if nnow > NOW_MAX {
        pr.push(format!("The roadmap has {nnow} items with status now; the limit is {NOW_MAX}."));
    }
    let mut seen: Vec<Option<i64>> = vec![];
    for (n, v) in items(pr, &data, "results").iter().enumerate() {
        let Some((it, wh)) = prep(pr, "results", n + 1, v, &["measure", "title", "figure", "caption", "date"]) else { continue };
        let m = measure(pr, it, &wh, nm);
        if let Some(n) = m.filter(|n| seen.contains(&Some(*n))) {
            pr.push(format!("{wh}: measure {n} already has a result."));
        }
        seen.push(m);
        let (f, bad) = page_figure(folder, it.get("figure"));
        if let Some(b) = bad {
            pr.push(format!("{wh}: {b}."));
        }
        let title = text(pr, it, "title", &wh, None);
        let caption = text(pr, it, "caption", &wh, Some((CAPTION_WORDS, true)));
        let date = text(pr, it, "date", &wh, None);
        out.results.push((json!({"measure": m, "title": title, "caption": caption, "date": date}), f));
    }
    for (n, v) in items(pr, &data, "side").iter().enumerate() {
        let Some((it, wh)) = prep(pr, "side", n + 1, v, &["title", "figure", "caption"]) else { continue };
        let (f, bad) = page_figure(folder, it.get("figure"));
        if let Some(b) = bad {
            pr.push(format!("{wh}: {b}."));
        }
        let title = text(pr, it, "title", &wh, None);
        let caption = text(pr, it, "caption", &wh, Some((CAPTION_WORDS, true)));
        out.side.push((json!({"title": title, "caption": caption}), f));
    }
    Ok(out)
}

/// The address of `plan/<f>` on the route that serves a project's photos, or None.
fn fig_url(name: &str, folder: &Path, f: Option<&str>) -> Result<Value, Error> {
    let Some(f) = f else { return Ok(Value::Null) };
    let p = folder.join("plan").join(f);
    match std::fs::symlink_metadata(&p) {
        Ok(m) => Ok(json!(format!("/api/plan-doc/{}/plan/{}?v={}", quote_all(name), quote_all(f), super::view::stamp(&m)))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(Error::io("stat", &p, e)),
    }
}

/// One agent heading of a project's correspondence.md, as the roster and the project page read it (job.py `who_headings`).
#[derive(Debug, Clone)]
pub struct Heading {
    pub title: String,
    pub sid: Option<String>,
    pub now: Option<String>,
    /// When the section last changed (any line, the Now line included), else the file's modification time.
    pub t: f64,
    pub file: String,
    pub mtime: f64,
}

/// The JSON of `GET /api/project-page` for one project. `row` is the project's DocView row (for the Waiting items), `heads` the headings
/// of its correspondence.md.
pub fn page_view(name: &str, d: &Path, row: Option<&Value>, heads: &[Heading], agents: &[Value], replaced: Option<&Value>) -> Result<Value, Error> {
    let obj = objective_resolve(d)?.0;
    let pg = page_read(d, obj.as_ref())?;
    let ms = page_measures(obj.as_ref());
    let mut nses: BTreeMap<&str, usize> = BTreeMap::new();
    for h in heads {
        if let Some(s) = &h.sid {
            *nses.entry(s).or_insert(0) += 1;
        }
    }
    let now: Vec<Value> = heads
        .iter()
        .filter(|h| h.now.is_some())
        .map(|h| {
            let by_session = h.sid.as_deref().filter(|s| nses.get(s) == Some(&1)).and_then(|s| session_name(Some(s), agents, replaced));
            // fallback: a session with several headings or no title is named by the heading
            json!({"session": by_session.unwrap_or_else(|| h.title.clone()), "text": h.now, "t": h.t})
        })
        .collect();
    let waiting: Vec<Value> = row
        .and_then(|r| r.get("waiting"))
        .and_then(Value::as_array)
        .map(|w| w.iter().map(|x| {
            let mut x = x.as_object().expect("a waiting item is an object").clone();
            // fallback: a Waiting item whose session has no title keeps its agent text
            let agent = session_name(x.get("session").and_then(Value::as_str), agents, replaced).map(Value::from).unwrap_or_else(|| x.get("agent").cloned().unwrap_or(Value::Null));
            x.insert("agent".into(), agent);
            Value::Object(x)
        }).collect())
        .unwrap_or_default(); // fallback: a project with no row has nothing waiting
    let mut results = vec![];
    for (r, f) in &pg.results {
        let mut r = r.as_object().expect("a result is an object").clone();
        r.insert("figure_url".into(), fig_url(name, d, f.as_deref())?);
        results.push(Value::Object(r));
    }
    let mut side = vec![];
    for (r, f) in &pg.side {
        let mut r = r.as_object().expect("a side item is an object").clone();
        r.insert("figure_url".into(), fig_url(name, d, f.as_deref())?);
        side.push(Value::Object(r));
    }
    // fallback: a project with no label shows its name, as Python
    let label = crate::web::labels::project_label(Some(name)).unwrap_or_else(|| name.to_string());
    let mut out = json!({
        "project": name, "label": label, "has_page": pg.has_page, "t": pg.t, "large": pg.large,
        // fallback: no objective is shown as null, as Python
        "objective": obj.map_or(Value::Null, Value::Object), "measures": ms,
        // fallback: no names given means names made from the measures, as Python
        "measure_names": pg.measure_names.unwrap_or_else(|| ms.iter().map(|m| page_measure_name(m)).collect()),
        "now": now, "waiting": waiting, "roadmap": pg.roadmap, "results": results, "side": side, "problems": pg.problems,
    });
    if let Some(o) = super::overview::listing(d) {
        out["overview"] = o;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn project(name: &str, claude: &str, page: &str) -> std::path::PathBuf {
        let d = scratch(name);
        std::fs::write(d.join("CLAUDE.md"), claude).unwrap();
        std::fs::create_dir_all(d.join("plan")).unwrap();
        std::fs::write(d.join("plan/page.json"), page).unwrap();
        d
    }

    const CLAUDE: &str = "# T\n\n## Objective\n\nObjective: Show the thing.\nConstraints: none\nMeasures: first (a; b); second thing.; third\nDone: soon\nNon-goals: x\n\n## Other\nObjective: ignored\n";

    #[test]
    fn the_objective_and_measures_as_python() {
        let d = project("page-obj", CLAUDE, "{}");
        let o = read_objective(&d).unwrap().unwrap();
        assert_eq!(o["objective"], "Show the thing.");
        assert_eq!(o["non_goals"], "x");
        // expected from Python page_measures / page_measure_name on the same CLAUDE.md
        let ms = page_measures(Some(&o));
        assert_eq!(ms, ["first (a; b)", "second thing", "third"]);
        assert_eq!(ms.iter().map(|m| page_measure_name(m)).collect::<Vec<_>>(), ["First", "Second thing", "Third"]);
        assert_eq!(page_measure_name("(x) lower case here"), "Lower case here");
    }

    #[test]
    fn a_pointer_follows_one_hop_and_names_every_failure() {
        let root = scratch("page-ptr");
        let mk = |n: &str, t: &str| {
            std::fs::create_dir_all(root.join(n)).unwrap();
            std::fs::write(root.join(n).join("CLAUDE.md"), t).unwrap();
        };
        mk("main", "## Objective\nObjective: Real one.\nMeasures: m\n");
        mk("a", "## Objective\nObjective: See `main` for this.\n");
        mk("b", "## Objective\nObjective: See `a`.\n");
        mk("c", "## Objective\nObjective: see the docs\n");
        mk("d", "## Objective\nObjective: see `d`\n");
        mk("e", "## Objective\nObjective: see `nowhere`\n");
        let r = |n: &str| objective_resolve(&root.join(n)).unwrap();
        assert_eq!(r("a").0.unwrap()["objective_from"], "main");
        assert_eq!(r("b").1, "pointer target `a` is itself a pointer (one hop only)");
        assert_eq!(r("c").1, "pointer names no folder in backticks");
        assert_eq!(r("d").1, "pointer points to its own folder");
        assert_eq!(r("e").1, "pointer target `nowhere` has no Objective");
        assert_eq!(r("main").1, "");
    }

    #[test]
    fn the_page_file_problems_are_named_in_order() {
        let page = r#"{"extra": 1, "large": "x", "measure_names": ["A"],
          "roadmap": [{"id": "r1", "title": "T", "status": "now", "measure": 9, "bogus": 1}, 3, {"title": "u", "status": "later", "note": 5}],
          "results": [{"measure": 1, "title": "R", "figure": "plan/nope.png", "caption": "one two"}, {"measure": 1, "figure": "x.png"}],
          "side": [{"title": "S", "figure": "plan/f.png", "caption": "a b c d e f g h i j k l m n o p q r s t u v w x y z"}]}"#;
        let d = project("page-problems", CLAUDE, page);
        std::fs::write(d.join("plan/f.png"), [0u8]).unwrap();
        let obj = objective_resolve(&d).unwrap().0;
        let pg = page_read(&d, obj.as_ref()).unwrap();
        // expected from Python page_read on the same files
        assert_eq!(
            pg.problems,
            [
                "Unknown key \"extra\" in the page file.",
                "\"large\" must be \"roadmap\" or \"results\".",
                "\"measure_names\" must give one name per measure (3); it gives 1.",
                "roadmap item 1 (T): unknown key \"bogus\".",
                "roadmap item 1 (T): measure 9 is not one of the 3 measures.",
                "roadmap item 2 must be an object.",
                "roadmap item 3 (u): \"note\" must be text.",
                "results item 1 (R): figure plan/nope.png does not exist.",
                "results item 2: measure 1 already has a result.",
                "results item 2: figure x.png is not an image directly in plan/.",
                "side item 1 (S): \"caption\" is over 25 words.",
            ]
        );
        assert_eq!(pg.roadmap[1]["status"], "later");
        assert!(pg.has_page && pg.t.is_some());
    }

    #[test]
    fn a_bad_file_is_reported_not_hidden() {
        let d = project("page-bad", CLAUDE, "[1]");
        assert_eq!(page_read(&d, None).unwrap().problems, ["The page file must hold one JSON object."]);
        std::fs::write(d.join("plan/page.json"), "{nope").unwrap();
        assert_eq!(page_read(&d, None).unwrap().problems, ["The page file is not valid JSON."]);
        let none = scratch("page-none");
        assert!(!page_read(&none, None).unwrap().has_page);
    }
}
