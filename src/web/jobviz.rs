//! `GET /api/job-viz/<job>`: what an opened job card draws live (plan/specs/job_viz.md). In: the job's log. Two kinds of line count:
//! `PROGRESS i/N name value name value ...` (or `name=value`) gives one curve per name, and `VIEW path` names a picture or page the
//! job keeps rewriting. Out: the curves (split where the step count restarts) and, for the picture, the project and the path the
//! existing project-file route serves (`/api/plan-doc/<project>/file`), so this route serves no file itself.

use super::http::{Out, Req};
use super::App;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

macro_rules! rx {
    ($p:expr) => {{
        static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        R.get_or_init(|| regex::Regex::new($p).expect("fixed pattern"))
    }};
}

/// The most of a log read: its last 8 MB. Older lines fall out of the curves of a very long, chatty job.
const TAIL_BYTES: u64 = 8 << 20;
/// The most points one curve sends; longer curves keep every k-th point and the last.
const MAX_POINTS: usize = 400;
/// The most curves one job sends.
const MAX_CURVES: usize = 12;

pub fn owns_get(path: &str) -> bool {
    path.starts_with("/api/job-viz/")
}

pub fn get(app: &Arc<App>, req: &Req) -> Out {
    let path = req.path();
    let jid = path.trim_start_matches("/api/job-viz/");
    if jid.is_empty() || !jid.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || c == b'-') {
        return Out::text(400, "bad id");
    }
    let rec = match app.ctx.state.read_job_opt(jid) {
        Ok(Some(r)) => r,
        Ok(None) => return Out::text(404, "no such job"),
        Err(e) => return Out::text(500, &format!("job record: {e}")),
    };
    let text = tail(&app.ctx.state.log_path(jid));
    let (metrics, view) = parse(&text);
    let cwd = rec.str("cwd").map(PathBuf::from);
    let (view, view_error) = match (view, cwd) {
        (None, _) => (Value::Null, Value::Null),
        (Some(_), None) => (Value::Null, json!("The job has no working folder, so its VIEW path cannot be found.")),
        (Some(v), Some(cwd)) => match locate(app, &cwd, &v) {
            Ok(x) => (x, Value::Null),
            Err(m) => (Value::Null, json!(m)),
        },
    };
    Out::json(200, &json!({"metrics": metrics, "view": view, "view_error": view_error}))
}

/// The last TAIL_BYTES of a file as text, starting at a whole line; a missing log is empty.
fn tail(p: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(p)?;
        let size = f.seek(SeekFrom::End(0))?;
        let from = size.saturating_sub(TAIL_BYTES);
        f.seek(SeekFrom::Start(from))?;
        let mut b = Vec::new();
        f.read_to_end(&mut b)?;
        if from > 0 {
            // fallback: a tail with no newline at all is one partial line, dropped whole
            let cut = b.iter().position(|&c| c == b'\n').map_or(b.len(), |i| i + 1);
            b.drain(..cut);
        }
        Ok(b)
    };
    match read() {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            crate::core::fallback::used("job viz log", format!("{}: {e}", p.display()), "no curves");
            String::new()
        }
    }
}

fn number(s: &str) -> Option<f64> {
    let s = s.trim_end_matches([',', ';']);
    if !s.bytes().any(|c| c.is_ascii_digit()) {
        return None;
    }
    // fallback: a word that is not a number is no value (it is a name or the label)
    s.parse::<f64>().ok().filter(|x| x.is_finite())
}

fn is_name(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(f) if f.is_ascii_alphabetic() || f == '_') && c.all(|x| x.is_ascii_alphanumeric() || "_.-".contains(x)) && s.len() <= 40
}

/// The name-value pairs after `PROGRESS i/N`: `nll 510456.05 rO 1.4` or `nll=510456.05`. Words without a number after them are
/// the progress label and are skipped.
fn pairs(rest: &str) -> Vec<(String, f64)> {
    let t: Vec<&str> = rest.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < t.len() {
        if let Some((k, v)) = t[i].split_once('=') {
            if let (true, Some(x)) = (is_name(k), number(v)) {
                out.push((k.to_string(), x));
            }
            i += 1;
        } else if is_name(t[i]) && i + 1 < t.len() && number(t[i + 1]).is_some() {
            out.push((t[i].to_string(), number(t[i + 1]).expect("checked")));
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

/// The curves and the last VIEW path of a log. A curve breaks into a new part where the step count goes back or its total changes
/// (a new fit, a new epoch loop); lines with no pairs (an outer loop's own progress) neither add points nor break curves.
fn parse(text: &str) -> (Value, Option<String>) {
    let prog = rx!(r"PROGRESS\s+(\d+(?:\.\d+)?)\s*/\s*(\d+(?:\.\d+)?)\s*(.*)");
    let mut names: Vec<String> = Vec::new();
    let mut segs: Vec<Vec<Vec<f64>>> = Vec::new();
    let mut last: Option<(f64, f64)> = None;
    let mut view = None;
    for line in text.lines() {
        let l = line.trim_end_matches('\r');
        if let Some(v) = l.trim_start().strip_prefix("VIEW ") {
            let v = v.trim();
            if !v.is_empty() {
                view = Some(v.to_string());
            }
            continue;
        }
        let Some(c) = prog.captures(l) else { continue };
        let ps = pairs(&c[3]);
        if ps.is_empty() {
            continue;
        }
        let (i, n) = (c[1].parse::<f64>().expect("the pattern matched digits"), c[2].parse::<f64>().expect("the pattern matched digits"));
        let restart = matches!(last, Some((li, ln)) if i < li || n != ln);
        last = Some((i, n));
        if restart {
            for s in segs.iter_mut() {
                s.push(Vec::new());
            }
        }
        for (k, x) in ps {
            let at = match names.iter().position(|m| *m == k) {
                Some(a) => a,
                None if names.len() < MAX_CURVES => {
                    names.push(k);
                    segs.push(vec![Vec::new()]);
                    names.len() - 1
                }
                None => continue,
            };
            segs[at].last_mut().expect("a curve has a part").push(x);
        }
    }
    let curves: Vec<Value> = names
        .iter()
        .zip(segs)
        .map(|(k, s)| {
            let s: Vec<Vec<f64>> = s.into_iter().filter(|p| !p.is_empty()).collect();
            json!({"name": k, "segs": thin(s)})
        })
        .collect();
    (Value::Array(curves), view)
}

/// Every k-th point of a long curve, and always each part's last point, so a curve sends at most about MAX_POINTS.
fn thin(segs: Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    let total: usize = segs.iter().map(Vec::len).sum();
    if total <= MAX_POINTS {
        return segs;
    }
    let k = total.div_ceil(MAX_POINTS);
    segs.into_iter()
        .map(|s| {
            let n = s.len();
            s.into_iter().enumerate().filter(|(i, _)| i % k == 0 || *i + 1 == n).map(|(_, x)| x).collect()
        })
        .collect()
}

/// A VIEW path (relative to the job's folder, or absolute) as the project and project-relative path the project-file route serves,
/// with the file's change time. Refused, with the reason, when the file is missing or in no project folder.
fn locate(app: &Arc<App>, cwd: &Path, v: &str) -> Result<Value, String> {
    let p = if Path::new(v).is_absolute() { PathBuf::from(v) } else { cwd.join(v) };
    let real = std::fs::canonicalize(&p).map_err(|e| format!("The job's picture {v} cannot be read: {e}."))?;
    let t = std::fs::metadata(&real).and_then(|m| m.modified()).map_err(|e| format!("The job's picture {v} cannot be read: {e}."))?;
    // fallback: a file time before 1970 reads as 0, so the card says the picture is old
    let t = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let mut d = real.parent();
    while let Some(dir) = d {
        if dir.join("correspondence.md").is_file() {
            // fallback: the root folder has no name and is no project; doc_dir refuses the empty name
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            // fallback: a project the dashboard cannot look up is not one it shows; the loop goes on to the parent and ends in the error below
            let known = app.docs.roots.doc_dir(&name).ok().flatten().and_then(|x| std::fs::canonicalize(x).ok());
            if known.as_deref() == Some(dir) {
                let rel = real.strip_prefix(dir).expect("dir is an ancestor").to_string_lossy().into_owned();
                return Ok(json!({"project": name, "path": rel, "t": t}));
            }
        }
        d = dir.parent();
    }
    Err(format!("The job's picture {v} is in no project folder the dashboard shows, so it is not served."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curves_split_where_steps_restart() {
        let log = "PROGRESS 0/3 label-free factors\nPROGRESS 5/300 nll 510.5 rO 1\nPROGRESS 10/300 nll 509.1 rO 1.4\n\
                   PROGRESS 1/3 label-free factors\nPROGRESS 5/300 nll 514.1 rO 1\nnoise\nPROGRESS 10/300 loss=2e-3 nll=512.7\nVIEW plan/a.png\nVIEW plan/b.png\n";
        let (m, v) = parse(log);
        assert_eq!(v.as_deref(), Some("plan/b.png"));
        assert_eq!(m[0]["name"], "nll");
        assert_eq!(m[0]["segs"], json!([[510.5, 509.1], [514.1, 512.7]]));
        assert_eq!(m[1]["segs"], json!([[1.0, 1.4], [1.0]]));
        assert_eq!(m[2]["name"], "loss");
        assert_eq!(m[2]["segs"], json!([[0.002]]));
    }

    #[test]
    fn labels_and_a_plain_progress_line_give_no_curve() {
        let (m, v) = parse("PROGRESS 6/13 fitting\nPROGRESS 46% half\nPROGRESS 279/729 library columns\n");
        assert_eq!(m, json!([]));
        assert_eq!(v, None);
    }

    #[test]
    fn long_curves_are_thinned_keeping_the_last_point() {
        let s = thin(vec![(0..1000).map(f64::from).collect()]);
        assert!(s[0].len() <= MAX_POINTS + 1);
        assert_eq!(*s[0].last().unwrap(), 999.0);
    }
}
