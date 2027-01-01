//! The people the user works with or knows of: how they connect, what to remember, and points to raise with each. One file of
//! the state folder ([`FILE`], mode 600): it is about real people, so it stays on this machine and in no repository. Every write
//! holds a lock, checks the whole book as it would be, and replaces the file by rename. Sessions add to it with `job person`;
//! an item's state is the user's, set by a tap in the page (`web/people.rs`).

use super::session::SessionId;
use super::state::{write_atomic, FileLock, Mode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

pub const FILE: &str = "people.json";
const LOCK_FILE: &str = "people.lock";

pub const NAME_MAX: usize = 80;
pub const PLACE_MAX: usize = 60;
pub const LINE_MAX: usize = 60;
pub const NOTE_MAX: usize = 200;
pub const TITLE_MAX: usize = 60;
pub const TEXT_MAX: usize = 300;
pub const PROJECT_MAX: usize = 80;
pub const TARGET_MAX: usize = 200;
pub const LABEL_MAX: usize = 40;
const PEOPLE_MAX: usize = 500;
const NOTES_MAX: usize = 50;
const ITEMS_MAX: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PersonId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    Open,
    Raised,
    Dropped,
}

/// Who set an item's state, and when (seconds since 1970).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub t: f64,
    pub by: String,
}

/// What an item's evidence is: a file of its project, or a step of its project's decision tree. Never an outside address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Path(String),
    Step(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub target: Target,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: ItemId,
    pub title: String,
    pub text: String,
    /// The folder name of the project it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The session that added it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filed_by: Option<SessionId>,
    /// `YYYY-MM-DD`.
    pub date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    pub state: ItemState,
    /// Absent while nobody has changed the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<Setting>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    pub id: PersonId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// A second place they belong to; the network bands a person by `place` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// Whom they connect through; none: directly from the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<PersonId>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub items: Vec<Item>,
}

/// The user's own node at the top of the network.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct You {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Book {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub you: Option<You>,
    #[serde(default)]
    pub people: Vec<Person>,
}

/// What a new or changed person is given. `None` leaves a field as it is; `Some("")` clears it.
#[derive(Clone, Debug, Default)]
pub struct Fields {
    pub place: Option<String>,
    pub also: Option<String>,
    pub line: Option<String>,
    /// A person's name; `""`, `none` or `you`: directly from the user.
    pub through: Option<String>,
}

/// What a new item is given; the id and state are the store's.
#[derive(Clone, Debug)]
pub struct NewItem {
    pub title: String,
    pub text: String,
    pub project: Option<String>,
    pub filed_by: Option<SessionId>,
    pub date: String,
    pub link: Option<Link>,
}

/// One line of 1 to `max` characters.
fn one_line(what: &str, s: &str, max: usize) -> Result<(), String> {
    let n = s.chars().count();
    if s.trim().is_empty() || n > max {
        return Err(format!("{what} must be 1 to {max} characters, got {n}"));
    }
    if s.chars().any(char::is_control) {
        return Err(format!("{what} must be one line without control characters"));
    }
    Ok(())
}

fn check_item(i: &Item) -> Result<(), String> {
    one_line("an item's title", &i.title, TITLE_MAX)?;
    one_line("an item's text", &i.text, TEXT_MAX)?;
    if let Some(p) = &i.project {
        one_line("project", p, PROJECT_MAX)?;
        if p.contains(['/', '\\']) || p.starts_with('.') {
            return Err(format!("project \"{p}\" must be a project's folder name"));
        }
    }
    if i.date.parse::<jiff::civil::Date>().is_err() || i.date.len() != 10 { // fallback: a date that does not parse is refused with an error right here
        return Err(format!("date \"{}\" must be YYYY-MM-DD", i.date));
    }
    if let Some(l) = &i.link {
        one_line("a link's label", &l.label, LABEL_MAX)?;
        let (Target::Path(t) | Target::Step(t)) = &l.target;
        one_line("a link", t, TARGET_MAX)?;
        if t.contains("://") || t.starts_with(['/', '~']) || t.split('/').any(|p| p == "..") {
            return Err(format!("link \"{t}\" must be a path inside the project or a step id, not an address"));
        }
        if i.project.is_none() {
            return Err("a link needs a project".into());
        }
    }
    Ok(())
}

/// Every rule of the book, on load and before each write.
pub fn check(b: &Book) -> Result<(), String> {
    if let Some(y) = &b.you {
        one_line("your name", &y.name, NAME_MAX)?;
        y.line.as_deref().map_or(Ok(()), |l| one_line("line", l, LINE_MAX))?; // fallback: no line is nothing to check
    }
    if b.people.len() > PEOPLE_MAX {
        return Err(format!("at most {PEOPLE_MAX} people"));
    }
    let ids: HashSet<&PersonId> = b.people.iter().map(|p| &p.id).collect();
    let mut names = HashSet::new();
    let mut items = HashSet::new();
    for p in &b.people {
        one_line("name", &p.name, NAME_MAX)?;
        let of = |e: String| format!("{}: {e}", p.name);
        for (what, v, max) in [("place", &p.place, PLACE_MAX), ("also", &p.also, PLACE_MAX), ("line", &p.line, LINE_MAX)] {
            if let Some(v) = v {
                one_line(what, v, max).map_err(of)?;
            }
        }
        if !names.insert(p.name.to_lowercase()) {
            return Err(format!("\"{}\" is there twice", p.name));
        }
        if p.id.0.is_empty() || b.people.iter().filter(|q| q.id == p.id).count() > 1 {
            return Err(of(format!("id \"{}\" is empty or used twice", p.id.0)));
        }
        if p.notes.len() > NOTES_MAX || p.items.len() > ITEMS_MAX {
            return Err(of(format!("at most {NOTES_MAX} notes and {ITEMS_MAX} items a person")));
        }
        for n in &p.notes {
            one_line("a note", n, NOTE_MAX).map_err(of)?;
        }
        for i in &p.items {
            check_item(i).map_err(of)?;
            if !items.insert(&i.id) {
                return Err(of(format!("item id \"{}\" is used twice", i.id.0)));
            }
        }
        // follow the chain up: it must reach the user
        let mut seen = HashSet::from([&p.id]);
        let mut at = p.through.as_ref();
        while let Some(t) = at {
            if !ids.contains(t) {
                return Err(of(format!("connects through \"{}\", who is not there", t.0)));
            }
            if !seen.insert(t) {
                return Err(of("connects through themselves in a circle".into()));
            }
            at = b.people.iter().find(|q| &q.id == t).and_then(|q| q.through.as_ref());
        }
    }
    Ok(())
}

/// A name as an id: lower-case letters and digits with single dashes.
fn slug(name: &str) -> String {
    let words: Vec<String> = name.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect();
    words.join("-")
}

impl Book {
    /// The person a name means: the exact name (any letter case), else the only name that starts with it.
    pub fn resolve(&self, name: &str) -> Result<usize, String> {
        let want = name.trim().to_lowercase();
        if want.is_empty() {
            return Err("give a name".into());
        }
        if let Some(i) = self.people.iter().position(|p| p.name.to_lowercase() == want) {
            return Ok(i);
        }
        let hits: Vec<usize> = (0..self.people.len()).filter(|&i| self.people[i].name.to_lowercase().starts_with(&want)).collect();
        match hits[..] {
            [i] => Ok(i),
            [] => Err(format!("no person \"{name}\" (job person list)")),
            _ => Err(format!("\"{name}\" is ambiguous: {}", hits.iter().map(|&i| self.people[i].name.as_str()).collect::<Vec<_>>().join(", "))),
        }
    }

    fn apply(&mut self, i: usize, f: Fields) -> Result<(), String> {
        let through = match f.through.as_deref().map(str::trim) {
            None => None,
            Some("" | "none" | "you") => Some(None),
            Some(n) => Some(Some(self.people[self.resolve(n)?].id.clone())),
        };
        let p = &mut self.people[i];
        for (slot, v) in [(&mut p.place, f.place), (&mut p.also, f.also), (&mut p.line, f.line)] {
            if let Some(v) = v {
                *slot = (!v.is_empty()).then_some(v);
            }
        }
        if let Some(t) = through {
            p.through = t;
        }
        Ok(())
    }

    pub fn add_person(&mut self, name: &str, f: Fields) -> Result<PersonId, String> {
        let name = name.trim();
        one_line("name", name, NAME_MAX)?;
        if self.people.iter().any(|p| p.name.to_lowercase() == name.to_lowercase()) {
            return Err(format!("\"{name}\" is already there (job person set)"));
        }
        let base = slug(name);
        if base.is_empty() {
            return Err(format!("name \"{name}\" holds no letter or digit"));
        }
        let mut id = PersonId(base.clone());
        let mut n = 1;
        while self.people.iter().any(|p| p.id == id) {
            n += 1;
            id = PersonId(format!("{base}-{n}"));
        }
        self.people.push(Person { id: id.clone(), name: name.into(), place: None, also: None, line: None, through: None, notes: vec![], items: vec![] });
        let last = self.people.len() - 1;
        if let Err(e) = self.apply(last, f) {
            self.people.pop();
            return Err(e);
        }
        Ok(id)
    }

    pub fn set_person(&mut self, name: &str, rename: Option<&str>, f: Fields) -> Result<PersonId, String> {
        let i = self.resolve(name)?;
        self.apply(i, f)?;
        if let Some(n) = rename {
            self.people[i].name = n.trim().into();
        }
        Ok(self.people[i].id.clone())
    }

    pub fn add_note(&mut self, name: &str, note: &str) -> Result<PersonId, String> {
        let i = self.resolve(name)?;
        self.people[i].notes.push(note.trim().into());
        Ok(self.people[i].id.clone())
    }

    pub fn add_item(&mut self, name: &str, new: NewItem) -> Result<(PersonId, ItemId), String> {
        let i = self.resolve(name)?;
        let n = self.people.iter().flat_map(|p| &p.items).filter_map(|x| x.id.0.strip_prefix('i')?.parse::<u64>().ok()).max().map_or(1, |n| n + 1); // fallback: an id of another shape is no number to count from, and the first item is i1
        let id = ItemId(format!("i{n}"));
        let NewItem { title, text, project, filed_by, date, link } = new;
        self.people[i].items.push(Item { id: id.clone(), title, text, project, filed_by, date, link, state: ItemState::Open, set: None });
        Ok((self.people[i].id.clone(), id))
    }

    /// The user's tap: raised, dropped, or open again.
    pub fn set_state(&mut self, person: &PersonId, item: &ItemId, state: ItemState, by: &str, t: f64) -> Result<(), String> {
        let p = self.people.iter_mut().find(|p| &p.id == person).ok_or_else(|| format!("no person \"{}\"", person.0))?;
        let i = p.items.iter_mut().find(|i| &i.id == item).ok_or_else(|| format!("{} has no item \"{}\"", p.name, item.0))?;
        i.state = state;
        i.set = Some(Setting { t, by: by.into() });
        Ok(())
    }

    /// The points still to raise.
    pub fn open_count(&self) -> usize {
        self.people.iter().flat_map(|p| &p.items).filter(|i| i.state == ItemState::Open).count()
    }
}

pub fn parse(text: &str) -> Result<Book, String> {
    let b: Book = serde_json::from_str(text).map_err(|e| format!("{FILE}: {e}"))?;
    check(&b).map_err(|e| format!("{FILE}: {e}"))?;
    Ok(b)
}

/// The book of the state folder `dir`; empty when there is no file.
pub fn load(dir: &Path) -> Result<Book, String> {
    match std::fs::read_to_string(dir.join(FILE)) {
        Ok(t) => parse(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::default()),
        Err(e) => Err(format!("cannot read {}: {e}", dir.join(FILE).display())),
    }
}

/// Read, change and write under the lock. Nothing is written unless the change succeeds and the whole book passes [`check`].
pub fn write<T>(dir: &Path, change: impl FnOnce(&mut Book) -> Result<T, String>) -> Result<T, String> {
    let _lock = FileLock::acquire(&dir.join(LOCK_FILE)).map_err(|e| e.to_string())?;
    let mut book = load(dir)?;
    let out = change(&mut book)?;
    check(&book)?;
    let text = serde_json::to_string_pretty(&book).expect("a book is JSON");
    write_atomic(&dir.join(FILE), text.as_bytes(), Mode::Secret).map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    // expected values: the rules of the People spec; every name is made up
    fn book() -> Book {
        let mut b = Book::default();
        b.add_person("Ada Example", Fields::default()).unwrap();
        b.add_person("Adam Sample", Fields { through: Some("Ada Example".into()), ..Fields::default() }).unwrap();
        b
    }

    fn item(title: &str, text: &str) -> NewItem {
        NewItem { title: title.into(), text: text.into(), project: None, filed_by: None, date: "2027-01-02".into(), link: None }
    }

    #[test]
    fn a_name_is_exact_or_a_unique_prefix_whatever_the_case() {
        let b = book();
        assert_eq!(b.resolve("ada example"), Ok(0));
        assert_eq!(b.resolve("ADAM"), Ok(1));
        let e = b.resolve("ad").unwrap_err();
        assert!(e.contains("Ada Example") && e.contains("Adam Sample"), "{e}");
        assert!(b.resolve("Zed").is_err());
        assert!(b.resolve(" ").is_err());
    }

    #[test]
    fn a_through_circle_or_a_missing_person_is_refused() {
        let mut b = book();
        assert_eq!(b.people[1].through, Some(PersonId("ada-example".into())));
        b.set_person("Ada Example", None, Fields { through: Some("Adam".into()), ..Fields::default() }).unwrap();
        assert!(check(&b).unwrap_err().contains("circle"));
        b.people[0].through = Some(PersonId("nobody".into()));
        assert!(check(&b).unwrap_err().contains("not there"));
        assert!(b.add_person("New One", Fields { through: Some("nobody".into()), ..Fields::default() }).is_err());
        assert_eq!(b.people.len(), 2, "a refused add leaves no person");
    }

    #[test]
    fn over_long_fields_and_outside_addresses_are_refused() {
        let ok = |f: &dyn Fn(&mut Book)| {
            let mut b = book();
            f(&mut b);
            check(&b)
        };
        assert!(ok(&|b| b.people[0].line = Some("x".repeat(60))).is_ok());
        assert!(ok(&|b| b.people[0].line = Some("x".repeat(61))).is_err());
        assert!(ok(&|b| b.people[0].notes.push("x".repeat(200))).is_ok());
        assert!(ok(&|b| b.people[0].notes.push("x".repeat(201))).is_err());
        assert!(ok(&|b| drop(b.add_item("Ada Example", item(&"x".repeat(60), &"y".repeat(300))).unwrap())).is_ok());
        assert!(ok(&|b| drop(b.add_item("Ada Example", item(&"x".repeat(61), "y")).unwrap())).is_err());
        assert!(ok(&|b| drop(b.add_item("Ada Example", item("x", &"y".repeat(301))).unwrap())).is_err());
        let address = |t: &str| {
            let mut i = item("x", "y");
            i.project = Some("demo".into());
            i.link = Some(Link { target: Target::Path(t.into()), label: "notes".into() });
            ok(&|b| drop(b.add_item("Ada Example", i.clone()).unwrap()))
        };
        assert!(address("plan/x.md").is_ok());
        assert!(address("https://example.com/x").is_err());
        assert!(address("/etc/hosts").is_err());
        assert!(address("../other/x.md").is_err());
        assert!(ok(&|b| drop(b.add_person("ada example", Fields::default()))).is_ok(), "the refused add changed nothing");
    }

    #[test]
    fn a_tap_records_who_and_when_and_lowers_the_open_count() {
        let mut b = book();
        let (p, i) = b.add_item("Ada Example", item("Ask about it", "Why?")).unwrap();
        let (_, j) = b.add_item("Adam", item("And this", "How?")).unwrap();
        assert_ne!(i, j);
        assert_eq!(b.open_count(), 2);
        b.set_state(&p, &i, ItemState::Raised, "the dashboard", 100.0).unwrap();
        assert_eq!(b.open_count(), 1);
        assert_eq!(b.people[0].items[0].set, Some(Setting { t: 100.0, by: "the dashboard".into() }));
        assert!(b.set_state(&p, &j, ItemState::Dropped, "x", 1.0).is_err(), "another person's item");
    }

    #[test]
    fn a_refused_write_leaves_the_file_and_the_file_is_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("people_store");
        assert_eq!(load(&d), Ok(Book::default()));
        write(&d, |b| b.add_person("Ada Example", Fields::default())).unwrap();
        assert!(write(&d, |b| b.add_note("Ada", &"x".repeat(201))).is_err());
        assert!(load(&d).unwrap().people[0].notes.is_empty());
        assert_eq!(std::fs::metadata(d.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(d.join(FILE), "not JSON").unwrap();
        assert!(load(&d).is_err());
        assert!(write(&d, |b| b.add_person("Bo Example", Fields::default())).is_err(), "a file that cannot be read is not written over");
    }
}
