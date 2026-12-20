//! The cluster status page and its live numbers (job.py `cluster_response`, `note_doc_view`): `GET /api/cluster` serves
//! `<opt_root>/jobs/plan/cluster_status.html`, `GET /api/cluster/live` serves `<state>/cluster_live.json` (the cards as HTML in JSON)
//! and `GET /api/cluster/nodes` serves `<state>/cluster_nodes.json` (the same sample as numbers per node, for the Map), all written by the Python
//! sampler `tools/cluster_status.py --watch` (the `jobs-cluster-status` service), which samples only while the page's view mark
//! `<state>/doc_views/jobs__cluster_status.html` is recent. Each answer touches that mark, so the sampler runs while the page is open.

use super::http::Out;
use super::App;
use crate::core::state::is_shadow;
use std::path::Path;

/// The page may fetch its live numbers from this server; nothing else is allowed.
const CLUSTER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; form-action 'none'; base-uri 'none'";

pub fn owns_get(path: &str) -> bool {
    matches!(path, "/api/cluster" | "/api/cluster/live" | "/api/cluster/nodes")
}

/// Marks that `<project>/plan/<file>` was just served (`<state>/doc_views/<name>__<file>`), so a sampler runs only while the page is
/// open. A name that is not a plain file name is ignored; a write failure is printed and never blocks serving. A server in shadow
/// mode (read only) marks nothing.
pub fn note_doc_view(state_dir: &Path, name: &str, file: &str) {
    let plain = |x: &str| !x.is_empty() && x.chars().all(|c| !c.is_control()) && !x.contains('/') && !x.starts_with('.');
    if !plain(name) || !plain(file) || is_shadow() {
        return;
    }
    let d = state_dir.join("doc_views");
    let r = std::fs::create_dir_all(&d).and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(d.join(format!("{name}__{file}"))).and_then(|f| f.set_modified(std::time::SystemTime::now())));
    if let Err(e) = r {
        eprintln!("job: could not mark a page view: {e}");
    }
}

/// The nodes sample with the config's `cluster_nodes` and `cluster_label` added, which tell the Map which machines to draw and what to call them.
fn with_config(sample: &[u8], nodes: &[String], cfg: &crate::core::config::Config) -> Result<Vec<u8>, String> {
    let mut v: serde_json::Value = serde_json::from_slice(sample).map_err(|e| e.to_string())?;
    let o = v.as_object_mut().ok_or("not an object")?;
    o.insert("cluster_nodes".into(), serde_json::json!(nodes));
    o.insert("cluster_label".into(), serde_json::json!(cfg.cluster_label));
    serde_json::to_vec(&v).map_err(|e| e.to_string())
}

/// `GET /api/cluster` (the page), `GET /api/cluster/live` (the latest sample as cards in JSON) and `GET /api/cluster/nodes` (the same
/// sample as numbers per node): 404 "no sample yet" while the sampler has written nothing.
pub fn get(app: &App, path: &str) -> Out {
    let page = path == "/api/cluster";
    let nodes = app.nodes.read().expect("the nodes list lock").clone(); // live: a machine added on the Setup page shows without a restart
    let (file, mime) = match path {
        "/api/cluster" => (app.ctx.cfg.opt_root.join("jobs/plan/cluster_status.html"), "text/html; charset=utf-8"),
        // no cluster in the configuration (every fresh install): an empty list, and the sampler is not woken
        "/api/cluster/nodes" if nodes.is_empty() => {
            return Out::json(200, &serde_json::json!({"cluster_nodes": [], "cluster_label": app.ctx.cfg.cluster_label})).header("Cache-Control", "no-store");
        }
        "/api/cluster/nodes" => {
            // the Map shows the nodes: the sampler runs while it is open, even before the first sample
            note_doc_view(app.ctx.state.dir(), "jobs", "cluster_status.html");
            (app.ctx.state.dir().join("cluster_nodes.json"), "application/json")
        }
        _ => (app.ctx.state.dir().join("cluster_live.json"), "application/json"),
    };
    let body = match std::fs::read(&file) {
        Ok(b) => b,
        // Python answers every read error as "no sample yet"; here only a missing file does, any other error is named
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Out::text(404, "no sample yet"),
        Err(e) => {
            eprintln!("job serve: cluster: cannot read {}: {e}", file.display());
            return Out::text(500, &format!("cannot read the cluster sample: {e}"));
        }
    };
    note_doc_view(app.ctx.state.dir(), "jobs", "cluster_status.html");
    let body = if path == "/api/cluster/nodes" {
        match with_config(&body, &nodes, &app.ctx.cfg) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("job serve: cluster: {} is not a JSON object: {e}", file.display());
                return Out::text(500, &format!("the cluster sample is not a JSON object: {e}"));
            }
        }
    } else {
        body
    };
    let mut out = Out::new(200, body, mime).gz().header("Cache-Control", "no-store").header("X-Content-Type-Options", "nosniff");
    if page {
        out = out.header("Content-Security-Policy", CLUSTER_CSP).header("Referrer-Policy", "no-referrer");
    }
    out
}
