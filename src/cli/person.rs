//! `job person`: the people the user works with or knows of, what to remember about them, and points to raise with them
//! (`core/people.rs`). A session adds; marking an item raised or dropped is the user's tap in the page, never this command.

use super::args::{parse, Spec, Stop, PERSON_ADD, PERSON_ITEM, PERSON_LIST, PERSON_NOTE, PERSON_SET, PERSON_SHOW, PERSON_YOU};
use super::ctx::{Ctx, Fail, Res};
use super::help;
use crate::core::people::{self, Book, Fields, Link, NewItem, Person, Target, You};
use crate::core::session::SessionId;

const ONLY_USER: &str = "only the user marks an item raised or dropped, by tapping on the dashboard's People page";

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job person: {m}"))
}

pub fn cmd_person(args: &[String]) -> Res<i32> {
    // asked of the words before any parse, so that no spelling of it reads as a mere usage error
    let states = ["--raised", "--dropped", "--drop", "--state"];
    if args.first().is_some_and(|a| ["raised", "raise", "dropped", "drop", "reopen", "mark"].contains(&a.as_str())) || args.iter().any(|a| states.iter().any(|f| a == f || a.starts_with(&format!("{f}=")))) {
        return Err(fail(ONLY_USER));
    }
    let spec: &'static Spec = match args.first().map(String::as_str) {
        Some("add") => &PERSON_ADD,
        Some("set") => &PERSON_SET,
        Some("note") => &PERSON_NOTE,
        Some("add-item") => &PERSON_ITEM,
        Some("list") => &PERSON_LIST,
        Some("show") => &PERSON_SHOW,
        Some("you") => &PERSON_YOU,
        Some("-h" | "--help") => {
            print!("{}", help::help("person").expect("person has a help text"));
            return Ok(0);
        }
        _ => {
            eprint!("{}\njob person: error: choose add, set, note, add-item, list, show or you\n", help::help("person").expect("person has a help text").split("\n\n").next().expect("a split has a first piece"));
            return Err(Fail::Code(2));
        }
    };
    let p = match parse(spec, &args[1..], 0) {
        Ok(p) => p,
        Err(Stop::Help(t)) => {
            print!("{t}");
            return Ok(0);
        }
        Err(Stop::Usage(t)) => {
            eprint!("{t}");
            return Err(Fail::Code(2));
        }
    };
    let ctx = Ctx::load()?;
    ctx.state.ensure_dirs()?;
    let dir = ctx.state.dir();
    let fields = || Fields { place: p.val("place").map(String::from), also: p.val("also").map(String::from), line: p.val("line").map(String::from), through: p.val("through").map(String::from) };
    match spec.cmd {
        "person add" => {
            let id = people::write(dir, |b| b.add_person(&p.pos[0], fields())).map_err(fail)?;
            println!("added {}", id.0);
        }
        "person set" => {
            let f = fields();
            if p.val("name").is_none() && f.place.is_none() && f.also.is_none() && f.line.is_none() && f.through.is_none() {
                return Err(fail("nothing to change"));
            }
            let id = people::write(dir, |b| b.set_person(&p.pos[0], p.val("name"), f)).map_err(fail)?;
            println!("changed {}", id.0);
        }
        "person note" => {
            let id = people::write(dir, |b| b.add_note(&p.pos[0], &p.pos[1])).map_err(fail)?;
            println!("noted on {}", id.0);
        }
        "person you" => {
            let you = You { name: p.pos[0].trim().to_string(), line: p.val("line").filter(|l| !l.is_empty()).map(String::from) };
            people::write(dir, |b| {
                b.you = Some(you);
                Ok(())
            })
            .map_err(fail)?;
            println!("set");
        }
        "person add-item" => {
            let item = new_item(&ctx, &p)?;
            let (who, id) = people::write(dir, |b| b.add_item(&p.pos[0], item)).map_err(fail)?;
            println!("added {} to {}", id.0, who.0);
        }
        "person list" => {
            let book = people::load(dir).map_err(fail)?;
            if p.flag("json") {
                println!("{}", serde_json::to_string(&book).expect("a book is JSON"));
            } else if book.people.is_empty() {
                println!("no people yet: job person add NAME");
            } else {
                for x in &book.people {
                    println!("{}", line_of(&book, x));
                }
            }
        }
        "person show" => {
            let book = people::load(dir).map_err(fail)?;
            let x = &book.people[book.resolve(&p.pos[0]).map_err(fail)?];
            if p.flag("json") {
                println!("{}", serde_json::to_string(x).expect("a person is JSON"));
            } else {
                println!("{}", line_of(&book, x));
                for n in &x.notes {
                    println!("  note: {n}");
                }
                for i in &x.items {
                    let state = serde_json::to_value(i.state).expect("a state is JSON");
                    // fallback: a state is a JSON string by its type
                    println!("  {} [{}] {} ({}): {}", i.id.0, state.as_str().unwrap_or_default(), i.title, i.date, i.text);
                }
            }
        }
        other => unreachable!("cmd_person has no {other}"),
    }
    Ok(0)
}

fn line_of(book: &Book, x: &Person) -> String {
    let mut s = x.name.clone();
    for part in [x.place.as_deref(), x.line.as_deref()].into_iter().flatten() { // fallback: a field that is absent adds nothing to the line
        s.push_str(" | ");
        s.push_str(part);
    }
    if let Some(t) = &x.through {
        let who = &book.people.iter().find(|q| &q.id == t).expect("a checked book holds every through").name;
        s.push_str(&format!(" | through {who}"));
    }
    let open = x.items.iter().filter(|i| i.state == people::ItemState::Open).count();
    if open > 0 {
        s.push_str(&format!(" | {open} to raise"));
    }
    s
}

/// The item the options describe. A link is looked up in its project, as the tree looks up its `--file` paths.
fn new_item(ctx: &Ctx, p: &super::args::Parsed) -> Res<NewItem> {
    let (Some(title), Some(text)) = (p.val("title"), p.val("text")) else { return Err(fail("add-item needs --title and --text")) };
    let project = p.val("project").map(String::from);
    let link = match p.val("link") {
        None if p.val("link_label").is_some() => return Err(fail("--link-label needs --link")),
        None => None,
        Some(l) => {
            let name = project.as_deref().ok_or_else(|| fail("--link needs --project"))?;
            Some(link_of(ctx, name, l, p.val("link_label"))?)
        }
    };
    let date = match p.val("date") {
        Some(d) => d.to_string(),
        None => crate::core::aside::clock(crate::core::when::now()).map_err(fail).map(|c| String::from(c.0))?,
    };
    Ok(NewItem { title: title.to_string(), text: text.to_string(), project, filed_by: SessionId::calling(), date, link })
}

fn link_of(ctx: &Ctx, project: &str, link: &str, label: Option<&str>) -> Res<Link> {
    if link.contains("://") {
        return Err(fail(format!("link \"{link}\": a link is a path in the project or a step id, never an address")));
    }
    let plain = !project.is_empty() && !project.contains(['/', '\\']) && !project.starts_with('.');
    // the page opens the file through the project's own route, which serves only a folder with a correspondence.md
    let dir = ctx.cfg.project_roots.iter().map(|r| r.join(project)).find(|d| plain && d.join("correspondence.md").is_file());
    let dir = dir.ok_or_else(|| fail(format!("project \"{project}\" is no folder with a correspondence.md under the project roots, so its link could not be opened")))?;
    let target = match super::evidence::bad_file(&dir, link)? {
        None => Target::Path(link.to_string()),
        Some(why) => match crate::core::tree::load(&dir) {
            Ok(t) if t.step(link).is_some() => Target::Step(link.to_string()),
            Ok(_) | Err(crate::core::tree::TreeError::NoFile) => return Err(fail(format!("link \"{link}\": {why}, and no step of {project}'s tree has that id"))),
            Err(e) => return Err(fail(e)),
        },
    };
    let label = match (label, &target) {
        (Some(l), _) => l.to_string(),
        (None, Target::Step(s)) => s.clone(),
        (None, Target::Path(f)) => std::path::Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| fail(format!("link \"{f}\" names no file")))?,
    };
    Ok(Link { target, label })
}
