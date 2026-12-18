//! `job app new NAME [--project P] [--url URL]`, `job app install FOLDER` and `job app ls [--json]` (spec plan/specs/apps_core.md, items 4 and 5).
//!
//! `new` makes the folder of an app with a starter page and an `app.toml`; the dashboard finds it at its next request, with no
//! rebuild and no restart. `ls` lists every app folder and the error of each broken `app.toml`.

use super::ctx::{Ctx, Fail, Res};
use crate::web::apps::manifest::{self, name_ok};
use serde_json::json;
use std::path::PathBuf;

const USAGE: &str = "usage: job app new NAME [--project P] [--url URL] [--note TEXT]\n       job app install FOLDER\n       job app ls [--json]\n\nnew  make the folder of an app: app.toml and a starter index.html (with --url, a link tile: app.toml only).\n     NAME: lower-case letters, digits, hyphens. Without --project the app is a system app (config key apps_dir).\n     With --project P it is <project root>/P/apps/NAME, shown under the project's name.\ninstall  copy a ready-made app folder (one with a valid app.toml, such as apps/voice in the source tree) into the system apps folder under its own name,\n         and write .job.json there, {\"state_dir\": the state folder}, which a command app reads. Refused if an app of that name exists. Remove an app by deleting its folder.\nls   list every app folder, what its app.toml declares and its error, if any.\n";

const STARTER: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>@NAME@</title>
<style>
  :root { color-scheme: light dark; font-family: system-ui, sans-serif; }
  body { margin: 0; padding: 16px; line-height: 1.45; }
  h1 { font-size: 1.2rem; margin: 0 0 8px; }
</style>
</head>
<body>
<h1>@NAME@</h1>
<p>This page is the app. Edit <code>index.html</code> in this folder; reload to see the change.</p>
<script>
  // This page runs sandboxed: it cannot read the dashboard's storage or call the dashboard's own /api/*.
  // For a server of its own, add `command`, `run` and `api = true` to app.toml and call fetch("api/...").
</script>
</body>
</html>
"#;

fn bad(msg: &str) -> Fail {
    eprintln!("{USAGE}job app: error: {msg}");
    Fail::Code(2)
}

pub fn cmd_app(ctx: &Ctx, args: &[String]) -> Res<i32> {
    match args.first().map(String::as_str) {
        None => Err(bad("the following arguments are required: new, install or ls")),
        Some("-h" | "--help") => {
            print!("{USAGE}");
            Ok(0)
        }
        Some("new") => new(ctx, &args[1..]),
        Some("install") => install(ctx, &args[1..]),
        Some("trust" | "untrust") => Err(Fail::Msg("job app trust: removed: install the app instead (`job app install PATH` copies it into your apps folder; a project app can only show a page)".into())),
        Some("ls") => ls(ctx, &args[1..]),
        Some(other) => Err(bad(&format!("invalid choice: {other:?} (choose from 'new', 'install', 'ls')"))),
    }
}

fn new(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let (mut name, mut project, mut url, mut note) = (None::<String>, None::<String>, None::<String>, None::<String>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or_else(|| bad(&format!("argument {what}: expected one argument")));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            "--project" => project = Some(value("--project")?),
            "--url" => url = Some(value("--url")?),
            "--note" => note = Some(value("--note")?),
            s if s.starts_with('-') => return Err(bad(&format!("unrecognized arguments: {s}"))),
            s if name.is_none() => name = Some(s.to_string()),
            s => return Err(bad(&format!("unrecognized arguments: {s}"))),
        }
    }
    let Some(name) = name else { return Err(bad("the following arguments are required: NAME")) };
    if !name_ok(&name) {
        return Err(bad(&format!("NAME {name:?} must be lower-case letters, digits and single hyphens, at most 40")));
    }
    if let Some(u) = &url {
        if !u.starts_with("https://") {
            return Err(bad(&format!("--url must start with https://, got {u:?}")));
        }
    }
    let base: PathBuf = match &project {
        None => ctx.cfg.apps_dir.clone(),
        Some(p) => {
            if p.is_empty() || p.contains('/') || p.starts_with('.') {
                return Err(bad(&format!("--project {p:?} must be a project folder name")));
            }
            match ctx.cfg.project_roots.iter().map(|r| r.join(p)).find(|d| d.is_dir()) {
                Some(d) => d.join("apps"),
                None => return Err(Fail::Msg(format!("job app: no project folder {p:?} under {}", ctx.cfg.project_roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")))),
            }
        }
    };
    // a name used by another folder app anywhere would make the second an error tile: refuse it here
    if let Some(f) = crate::web::apps::scan(&ctx.cfg.apps_dir, &ctx.cfg.project_roots).iter().find(|f| f.name == name) {
        return Err(Fail::Msg(format!("job app: the name {name:?} is already used by {}", f.dir.display())));
    }
    let dir = base.join(&name);
    std::fs::create_dir_all(&base).map_err(|e| Fail::Msg(format!("job app: cannot make {}: {e}", base.display())))?;
    std::fs::create_dir(&dir).map_err(|e| Fail::Msg(format!("job app: cannot make {}: {e}", dir.display())))?;
    let note = note.unwrap_or_else(|| name.clone()); // fallback: a note not given is the app's name
    let mut toml = format!("name = {:?}\nnote = {:?}\n", name, note);
    match &url {
        Some(u) => toml += &format!("url = {u:?}\n"),
        None => {
            toml += "page = \"index.html\"\n";
            let p = dir.join("index.html");
            std::fs::write(&p, STARTER.replace("@NAME@", &name)).map_err(|e| Fail::Msg(format!("job app: cannot write {}: {e}", p.display())))?;
        }
    }
    let p = dir.join("app.toml");
    std::fs::write(&p, toml).map_err(|e| Fail::Msg(format!("job app: cannot write {}: {e}", p.display())))?;
    manifest::load(&dir).map_err(|e| Fail::Msg(format!("job app: the app.toml just written does not check: {e}")))?;
    println!("made {}", dir.display());
    println!("the dashboard shows it in the Apps tab at its next refresh (open /apps/{name}/)");
    Ok(0)
}

/// Copies `from` into `to` (files and folders; names starting with `.` and `__pycache__` are left out).
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir(to).map_err(|e| format!("cannot make {}: {e}", to.display()))?;
    for e in std::fs::read_dir(from).map_err(|e| format!("cannot read {}: {e}", from.display()))? {
        let e = e.map_err(|e| format!("cannot read {}: {e}", from.display()))?;
        let name = e.file_name();
        let n = name.to_string_lossy();
        if n.starts_with('.') || n == "__pycache__" {
            continue;
        }
        let t = e.file_type().map_err(|e| format!("cannot read {}: {e}", e_path(&name, from)))?;
        if t.is_dir() {
            copy_tree(&e.path(), &to.join(&name))?;
        } else if t.is_file() {
            std::fs::copy(e.path(), to.join(&name)).map_err(|e| format!("cannot copy {}: {e}", e_path(&name, from)))?;
        } else {
            return Err(format!("{} is neither a file nor a folder", e_path(&name, from)));
        }
    }
    Ok(())
}

/// A command as it will run: each word quoted, the program by its full path (an interpreter is looked up on the PATH, as the supervisor does).
fn shown(dir: &std::path::Path, words: &[String]) -> String {
    let mut v = manifest::argv(dir, words, false);
    if manifest::INTERPRETERS.contains(&words[0].as_str()) {
        let found = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(&words[0])).find(|c| c.is_file()));
        match found {
            Some(p) => v[0] = p.display().to_string(),
            None => return format!("{} (\"{}\" is not on the PATH: the app will not start)", v.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" "), words[0]),
        }
    }
    v.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" ")
}

fn e_path(name: &std::ffi::OsStr, from: &std::path::Path) -> String {
    from.join(name).display().to_string()
}

fn install(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let mut src = None::<String>;
    for a in args {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            s if s.starts_with('-') => return Err(bad(&format!("unrecognized arguments: {s}"))),
            s if src.is_none() => src = Some(s.to_string()),
            s => return Err(bad(&format!("unrecognized arguments: {s}"))),
        }
    }
    let Some(src) = src else { return Err(bad("the following arguments are required: FOLDER")) };
    let from = std::fs::canonicalize(&src).map_err(|e| Fail::Msg(format!("job app: {src:?} is not a folder: {e}")))?;
    if !from.is_dir() {
        return Err(Fail::Msg(format!("job app: {src:?} is not a folder")));
    }
    let Some(name) = from.file_name().map(|n| n.to_string_lossy().into_owned()) else { return Err(Fail::Msg(format!("job app: {src:?} has no folder name to use as the app's address"))) };
    if !name_ok(&name) {
        return Err(Fail::Msg(format!("job app: the folder name {name:?} must be lower-case letters, digits and single hyphens, at most 40: it is the app's address")));
    }
    manifest::load(&from).map_err(|e| Fail::Msg(format!("job app: {src}: {e}")))?;
    if let Some(f) = crate::web::apps::scan(&ctx.cfg.apps_dir, &ctx.cfg.project_roots).iter().find(|f| f.name == name && f.project.is_none()) { // a project app of that name is no obstacle: the repo's own apps/voice is installed this way
        return Err(Fail::Msg(format!("job app: the name {name:?} is already used by {}", f.dir.display())));
    }
    let to = ctx.cfg.apps_dir.join(&name);
    std::fs::create_dir_all(&ctx.cfg.apps_dir).map_err(|e| Fail::Msg(format!("job app: cannot make {}: {e}", ctx.cfg.apps_dir.display())))?;
    // the copy is made in a dot-named staging folder (the server's scan skips dot names), checked there, and renamed into place: no
    // half-copied or failed install is ever visible under the app's name
    let staging = ctx.cfg.apps_dir.join(format!(".{name}.staging-{}", std::process::id()));
    let mut installed = None;
    let made = copy_tree(&from, &staging).and_then(|()| {
        let j = json!({"state_dir": ctx.cfg.state_dir, "source": from});
        std::fs::write(staging.join(".job.json"), j.to_string()).map_err(|e| format!("cannot write {}: {e}", staging.join(".job.json").display()))?;
        manifest::load(&staging).map(|m| installed = Some(m)).map_err(|e| format!("the copy is not a working app: {e}"))?;
        if to.exists() {
            return Err(format!("{} appeared while the copy was made", to.display()));
        }
        std::fs::rename(&staging, &to).map_err(|e| format!("cannot move the copy into place at {}: {e}", to.display()))
    });
    if let Err(e) = made {
        let left = match std::fs::remove_dir_all(&staging) {
            Ok(()) => String::new(),
            Err(c) if c.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(c) => format!(" (and the staging copy {} could not be removed: {c})", staging.display()),
        };
        return Err(Fail::Msg(format!("job app: install of {src} failed: {e}{left}")));
    }
    println!("installed {} (a copy: a later change in {} changes nothing here; install again to update)", to.display(), from.display());
    // what the copy will run, read from the copy
    let m = installed.expect("a successful install read the copy");
    println!("parts:   {}", m.parts().join(" "));
    // fallback: an app with no command says so; nothing is run for it
    println!("command: {}", m.command.as_ref().map_or("(none)".to_string(), |c| shown(&to, c)));
    println!("the dashboard picks it up at its next refresh (within about 20 s)");
    Ok(0)
}

fn ls(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let mut json_out = false;
    for a in args {
        match a.as_str() {
            "--json" => json_out = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            s => return Err(bad(&format!("unrecognized arguments: {s}"))),
        }
    }
    let apps = crate::web::apps::scan(&ctx.cfg.apps_dir, &ctx.cfg.project_roots);
    if json_out {
        let v: Vec<_> = apps.iter().map(|f| json!({"name": f.name, "where": f.project.clone().unwrap_or_else(|| "system".to_string()), "dir": f.dir, "parts": f.manifest.as_ref().map(|m| m.parts()).unwrap_or_default(), "error": f.manifest.as_ref().err()})).collect(); // fallback: a broken app shows no parts and its error
        println!("{}", serde_json::to_string_pretty(&v).expect("a JSON value always serialises"));
        return Ok(0);
    }
    if apps.is_empty() {
        println!("no apps (system folder {}; project apps are <project>/apps/NAME)", ctx.cfg.apps_dir.display());
        return Ok(0);
    }
    let w = apps.iter().map(|f| f.name.len()).max().expect("not empty");
    for f in &apps {
        let place = f.project.clone().unwrap_or_else(|| "system".to_string()); // fallback: an app with no project is a system app
        match &f.manifest {
            Ok(m) => println!("{:w$}  {:12}  {}", f.name, place, m.parts().join(" ")),
            Err(e) => println!("{:w$}  {:12}  ERROR {e}", f.name, place),
        }
    }
    Ok(0)
}
