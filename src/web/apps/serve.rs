//! The routes of the Apps tab and the add-ons: `/api/apps`, `/api/addons`, `/api/app-preview/<slug>`, `/app-file/<slug>`, `/apps/<name>/...`.
//!
//! Every answer from `/apps/<name>/` (a page, any file, an add-on's proxied answer) carries `Content-Security-Policy: sandbox ...`
//! (no `allow-same-origin`), whatever its type, so a page of the app, an SVG it navigates to or an answer from its command runs with an
//! opaque origin and cannot read the dashboard's storage or call its `/api/*` with the dashboard's rights. The two files that must run
//! in the dashboard's own origin, the `inject` script and the service worker, are the exception; the viewer's frame has no
//! `allow-same-origin` either. Its own API calls go to
//! `/apps/<name>/api/*`, which this server forwards to the add-on's port. The server adds a small script to the page's start that
//! puts a per-app token (`X-App-Token`) on those calls; a call from another site's frame has none and gets 403, so no other page
//! can reach an add-on through the visitor's browser (see `origin_rule`).

use super::{file_app::Refused, manifest, proxy, FolderApp};
use crate::web::http::{asset_reply, host_ok, netloc, Out, Req};
use crate::web::App;
use std::sync::Arc;

/// The most a request to an add-on's API may carry.
pub const API_BODY_MAX: usize = 1 << 20;
/// How long a first request waits for a command that was just started to listen.
const START_WAIT_S: f64 = 8.0;
/// `Content-Security-Policy` of every answer from an app (except its inject script and service worker).
pub const PAGE_CSP: &str = "sandbox allow-scripts allow-forms allow-popups allow-modals allow-downloads";
const FILE_MAX: u64 = 32 << 20;

pub fn owns(path: &str) -> bool {
    matches!(path, "/api/apps" | "/api/addons") || path.starts_with("/api/app-preview/") || path.starts_with("/app-file/") || path.starts_with("/apps/")
}

/// Percent-encode a relative path for a URL (letters, digits and `._~/-` stay).
pub fn encode_path(p: &str) -> String {
    p.bytes().map(|b| if b.is_ascii_alphanumeric() || b"._~/-".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = s.get(i + 1..i + 3)?;
            // fallback: a bad percent escape makes the path not found
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    // fallback: a path that is not UTF-8 is not found
    String::from_utf8(out).ok()
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().expect("rsplit yields a piece").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "pdf" => "application/pdf",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "webmanifest" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The script the server puts at the start of an app's page: `window.JOB_APP` and the token on every `fetch` and XMLHttpRequest to
/// the app's own API (`/apps/<name>/api/`), so the page's calls pass the origin rule without the author doing anything.
pub fn with_token(html: &str, name: &str, token: &str) -> String {
    let script = format!(
        "<script>(function(){{var N={n},T={t},P=\"/apps/\"+N+\"/api/\",A=function(u){{try{{return new URL(u,location.href)}}catch(e){{return null}}}};\
window.JOB_APP={{name:N,base:\"/apps/\"+N+\"/\",token:T}};var F=window.fetch;\
window.fetch=function(i,o){{var u=A(typeof i===\"string\"||i instanceof URL?i:i&&i.url);if(u&&u.pathname.indexOf(P)===0){{if(i instanceof Request){{var h=new Headers(i.headers);h.set(\"X-App-Token\",T);i=new Request(i,{{headers:h}})}}else{{o=Object.assign({{}},o||{{}});var g=new Headers(o.headers||{{}});g.set(\"X-App-Token\",T);o.headers=g}}}}return F.call(this,i,o)}};\
var O=XMLHttpRequest.prototype.open,S=XMLHttpRequest.prototype.send;XMLHttpRequest.prototype.open=function(m,u){{this.__u=u;return O.apply(this,arguments)}};\
XMLHttpRequest.prototype.send=function(b){{var u=A(this.__u);if(u&&u.pathname.indexOf(P)===0)this.setRequestHeader(\"X-App-Token\",T);return S.call(this,b)}}}})()</script>",
        n = serde_json::to_string(name).expect("a name serialises"),
        t = serde_json::to_string(token).expect("a token serialises")
    );
    let lower = html.to_ascii_lowercase();
    match lower.find("<head").and_then(|i| lower[i..].find('>').map(|j| i + j + 1)) {
        Some(at) => format!("{}{script}{}", &html[..at], &html[at..]),
        None => format!("{script}{html}"),
    }
}

/// `/apps/<name>[/rest]` -> `(name, rest)`.
fn split(path: &str) -> Option<(&str, &str)> {
    let r = path.strip_prefix("/apps/")?;
    // fallback: a path with no further slash has an empty rest
    Some(r.split_once('/').unwrap_or((r, "")))
}

pub fn get(app: &Arc<App>, req: &Req) -> Out {
    let path = req.path();
    match path.as_str() {
        "/api/apps" => {
            app.apps.embed.note_site(&req.host_name());
            app.apps.rescan();
            Out::json(200, &serde_json::Value::Array(app.apps.list(crate::core::when::now()))).header("Cache-Control", "no-cache")
        }
        "/api/addons" => {
            app.apps.rescan();
            Out::json(200, &serde_json::Value::Array(app.apps.addons())).header("Cache-Control", "no-cache")
        }
        p if p.starts_with("/api/app-preview/") => match app.apps.preview_file(&p["/api/app-preview/".len()..]) {
            Some(f) => match std::fs::read(&f) {
                Ok(b) => Out::new(200, b, "image/jpeg").header("Cache-Control", "private, max-age=86400"),
                Err(e) => Out::text(500, &format!("cannot read {}: {e}", f.display())),
            },
            None => Out::text(404, "no preview"),
        },
        p if p.starts_with("/app-file/") => own_file(app, req, &p["/app-file/".len()..]),
        p => app_get(app, req, p),
    }
}

/// `/app-file/<slug>`: an owner's own file. The ETag is a hash of the bytes. `X-Offline-File` tells the service worker to keep
/// the answer. A refused entry is 422, not 5xx: the worker takes 5xx for an unreachable machine and would show its old copy.
/// A file that is gone is 410: then the worker does show its copy.
fn own_file(app: &Arc<App>, req: &Req, slug: &str) -> Out {
    let Some(entry) = app.apps.file_app(slug) else { return Out::text(404, "no such file") };
    let (f, body) = match entry.and_then(|f| f.read().map(|b| (f, b))) {
        Ok(x) => x,
        Err(e) => return Out::text(if matches!(e, Refused::Gone(_)) { 410 } else { 422 }, e.why()),
    };
    let ct = mime(&f.file.to_string_lossy());
    let policy = f.policy();
    let mut headers = vec![("Content-Security-Policy", policy.as_str()), ("X-Content-Type-Options", "nosniff"), ("Referrer-Policy", "no-referrer")];
    if f.offline {
        headers.push(("X-Offline-File", "1"));
    }
    let etag = &crate::web::assets::sha1_hex(&[&body])[..16];
    // pictures and PDFs are compressed already
    asset_reply(req, &body, etag, ct, "no-cache", ct.starts_with("text/") || ct == "image/svg+xml", &headers)
}

/// The app of this request, or the answer that says why not.
fn app_of(app: &Arc<App>, name: &str) -> Result<(FolderApp, manifest::Manifest), Out> {
    let Some(f) = app.apps.find(name) else { return Err(Out::text(404, &format!("no app {name}"))) };
    match f.manifest.clone() {
        Ok(m) => Ok((f, m)),
        Err(e) => Err(Out::text(500, &format!("app {name}: {e}"))),
    }
}

fn app_get(app: &Arc<App>, req: &Req, path: &str) -> Out {
    let Some((name, rest)) = split(path) else { return Out::text(404, "not found") };
    if !manifest::name_ok(name) {
        return Out::text(404, "not found");
    }
    if rest.is_empty() && !path.ends_with('/') {
        let q = req.query();
        return Out::text(301, "").header("Location", &format!("/apps/{name}/{}", if q.is_empty() { String::new() } else { format!("?{q}") }));
    }
    let (f, m) = match app_of(app, name) {
        Ok(x) => x,
        Err(o) => return o,
    };
    // only the dashboard, the app's own page or a command-line client keeps a `while-open` command running: a request from another
    // site (a cross-site image, link or script) is answered but does not start anything
    // fallback: a request from another site is answered but does not mark the app open
    if !rest.starts_with("api/") && origin_rule(req, &app.apps.token(&f), false).is_ok() {
        app.apps.mark(name, crate::core::when::now());
    }
    match rest {
        "" => match &m.page {
            Some(p) => file(app, &f, p, false),
            None => Out::text(404, &format!("app {name} has no page")),
        },
        "_open" => Out::new(204, "", "text/plain").header("Cache-Control", "no-store"),
        "sw.js" if m.service_worker.is_some() => file(app, &f, m.service_worker.as_deref().expect("checked"), true),
        r if r.starts_with("api/") => api(app, &f, &m, req, r),
        r => match decode(r) {
            Some(rel) if !rel.contains('\\') && !rel.contains('\0') && rel.split('/').all(|c| !c.starts_with('.')) && rel != "app.toml" => file(app, &f, &rel, m.inject.as_deref() == Some(rel.as_str())),
            _ => Out::text(404, "not found"),
        },
    }
}

/// The file `rel` of an app. `own_origin`: its inject script or service worker, which run in the dashboard's origin and so carry no sandbox.
fn file(app: &Arc<App>, f: &FolderApp, rel: &str, own_origin: bool) -> Out {
    let full = match manifest::file_in(&f.dir, rel) {
        Ok(p) => p,
        Err(e) => return Out::text(404, &format!("app {}: {e}", f.name)),
    };
    match std::fs::metadata(&full) {
        Ok(md) if md.len() > FILE_MAX => return Out::text(413, &format!("app {}: `{rel}` is over {} MB", f.name, FILE_MAX >> 20)),
        Ok(_) => {}
        Err(e) => return Out::text(500, &format!("app {}: cannot read `{rel}`: {e}", f.name)),
    }
    let body = match std::fs::read(&full) {
        Ok(b) => b,
        Err(e) => return Out::text(500, &format!("app {}: cannot read `{rel}`: {e}", f.name)),
    };
    let ct = mime(&full.to_string_lossy());
    if own_origin {
        return Out::new(200, body, ct).header("Cache-Control", "no-cache");
    }
    if !ct.starts_with("text/html") {
        return Out::new(200, body, ct).header("Cache-Control", "no-cache").header("Content-Security-Policy", PAGE_CSP).header("X-Content-Type-Options", "nosniff");
    }
    let page = with_token(&String::from_utf8_lossy(&body), &f.name, &app.apps.token(f));
    Out::new(200, page, ct).header("Cache-Control", "no-cache").header("Content-Security-Policy", PAGE_CSP).header("Referrer-Policy", "no-referrer")
}

// ---------------------------------------------------------------- the API proxy

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Why a request to an add-on's API is refused, or what `Access-Control-Allow-Origin` it gets (`Ok(Some("null"))` for an app page).
/// Allowed: a request that does not come from another site (no `Origin` and no cross-site `Sec-Fetch-Site`: a command-line client,
/// the dashboard page; or an `Origin` that is this server), the preflight of an app page (it carries nothing), and a request
/// carrying this app's token (`X-App-Token`, put on the page's own `fetch` calls by the script the server adds to the page). A
/// sandboxed frame of another site has no token, because it cannot read the page that holds it: it gets 403.
pub fn origin_rule(req: &Req, token: &str, preflight: bool) -> Result<Option<&'static str>, Out> {
    let host = req.header("Host").unwrap_or("").to_lowercase(); // fallback: a request with no Host header has an empty one; the Host check refuses it
    let origin = req.header("Origin").filter(|o| !o.is_empty());
    let own = match origin {
        Some(o) => netloc(o).to_lowercase() == host,
        None => req.header("Sec-Fetch-Site").is_none_or(|s| s == "same-origin" || s == "none"),
    };
    if own {
        return Ok(None);
    }
    let opaque = origin == Some("null");
    if (preflight && opaque) || req.header("X-App-Token").is_some_and(|t| ct_eq(t.as_bytes(), token.as_bytes())) {
        return Ok(opaque.then_some("null"));
    }
    Err(Out::text(403, "forbidden: an add-on's API answers the dashboard and the app's own page only"))
}

/// Does the server read the body of this POST to an add-on? Host rule and a plausible origin first (the token is judged later, with the
/// app): a foreign site's POST is not read.
pub fn wants_body(req: &Req) -> bool {
    let host = req.header("Host").unwrap_or("").to_lowercase(); // fallback: a request with no Host header has an empty one; the Host check refuses it
    let origin_ok = req.header("Origin").is_none_or(|o| o.is_empty() || o == "null" || netloc(o).to_lowercase() == host);
    host_ok(&host) && origin_ok && split(&req.path()).is_some_and(|(_, r)| r.starts_with("api/")) && req.content_length.is_some_and(|n| n <= API_BODY_MAX)
}

fn api(app: &Arc<App>, f: &FolderApp, m: &manifest::Manifest, req: &Req, rest: &str) -> Out {
    let cors = match origin_rule(req, &app.apps.token(f), req.method == "OPTIONS") {
        Ok(c) => c,
        Err(o) => return o,
    };
    app.apps.mark(&f.name, crate::core::when::now()); // the call is the dashboard's or the app's own: the command should run
    if !m.api {
        return Out::text(404, &format!("app {} declares no `api`, so it has no API", f.name));
    }
    let acao = |mut o: Out| {
        if let Some(c) = cors {
            o = o.header("Access-Control-Allow-Origin", c);
        }
        o.header("Vary", "Origin").header("Content-Security-Policy", PAGE_CSP).header("X-Content-Type-Options", "nosniff")
    };
    if req.method == "OPTIONS" {
        // a preflight that names no headers asks for the content type only
        let want = req.header("Access-Control-Request-Headers").filter(|h| h.bytes().all(|c| (0x20..0x7f).contains(&c))).unwrap_or("Content-Type"); // fallback: see the line above
        return acao(Out::new(204, "", "text/plain")).header("Access-Control-Allow-Methods", "GET, POST").header("Access-Control-Allow-Headers", want).header("Access-Control-Max-Age", "600");
    }
    let q = req.query();
    let path = format!("/{rest}{}", if q.is_empty() { String::new() } else { format!("?{q}") });
    // the command has a port only once the loop has started it (the mark above wakes the loop)
    let t0 = std::time::Instant::now();
    let (port, secret) = loop {
        if let Some(e) = app.apps.run.endpoint(&f.name) {
            break e;
        }
        if t0.elapsed().as_secs_f64() >= START_WAIT_S {
            // fallback: a command with no recorded error says it was not started in time, which is all that is known
            let why = app.apps.run.error(&f.name).unwrap_or_else(|| "it was not started in time".to_string());
            return acao(Out::text(502, &format!("app {}: the add-on's command is not running: {why}", f.name)));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    match proxy::forward(&proxy::Call { port, secret: &secret, method: &req.method, path: &path, content_type: req.header("Content-Type"), accept: req.header("Accept"), body: &req.body }, START_WAIT_S - t0.elapsed().as_secs_f64().min(START_WAIT_S)) {
        Ok(up) => {
            let ct = up.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.clone());
            let mut o = Out::new(up.code, up.body, ct.as_deref().unwrap_or("application/octet-stream")); // fallback: an answer with no content type is binary data
            if let Some((_, d)) = up.headers.iter().find(|(k, v)| k.eq_ignore_ascii_case("content-disposition") && v.bytes().all(|c| (0x20..0x7f).contains(&c))) {
                o = o.header("Content-Disposition", d);
            }
            acao(o.header("Cache-Control", "no-store"))
        }
        Err(e) => {
            eprintln!("job serve: app {}: {e}", f.name);
            acao(Out::text(502, &format!("app {}: {e}", f.name)))
        }
    }
}

/// `POST /apps/<name>/api/*` and `OPTIONS` (the preflight of an app page's POST).
pub fn post(app: &Arc<App>, req: &Req) -> Out {
    // fallback: a request with no Host header has an empty one; the Host check then refuses it
    if !host_ok(req.header("Host").unwrap_or("")) {
        return Out::text(403, "forbidden host");
    }
    let path = req.path();
    let Some((name, rest)) = split(&path) else { return Out::text(404, "not found") };
    if !manifest::name_ok(name) || !rest.starts_with("api/") {
        return Out::text(404, "not found");
    }
    if req.content_length.is_some_and(|n| n > API_BODY_MAX) {
        return Out::text(413, "the request is too large for an add-on");
    }
    let (f, m) = match app_of(app, name) {
        Ok(x) => x,
        Err(o) => return o,
    };
    api(app, &f, &m, req, rest)
}
