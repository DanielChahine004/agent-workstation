//! The number trail of `job step`: a project with `plan/number_trail.toml` writes the numbers of a step's `result` and
//! `found` as slots that name a file, its resolver reads them (one call a command), and the step keeps the template and the
//! sources. With `refuse = true` a number written by hand is refused.

use crate::run::proc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

pub const SWITCH: &str = "plan/number_trail.toml";
/// The step's field that holds the templates and sources.
pub const KEY: &str = "number_trail";
/// The step's fields that may hold slots, in the order they are filled.
const FIELDS: [&str; 2] = ["result", "found"];
const LIMIT: Duration = Duration::from_secs(20);

/// The project's switch file. Every key is needed.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Switch {
    resolver: Vec<String>,
    refuse: bool,
    terms: Vec<String>,
    nouns: Vec<String>,
}

fn switch(dir: &Path) -> Result<Option<Switch>, String> {
    let text = match std::fs::read_to_string(dir.join(SWITCH)) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {SWITCH}: {e}")),
    };
    let s: Switch = toml::from_str(&text).map_err(|e| format!("{SWITCH}: {}", e.to_string().trim_end()))?;
    if s.resolver.is_empty() {
        return Err(format!("{SWITCH}: resolver names no program"));
    }
    Ok(Some(s))
}

/// One value slot, as the resolver is asked it.
#[derive(Serialize, Debug, PartialEq)]
struct Request {
    slot: String,
    file: String,
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    select: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<String>,
    col: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fmt: Option<String>,
}

/// A cell as the resolver read it.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum Cell {
    Number(Number),
    Text(String),
}

/// The resolver's answer for a slot it resolved.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Resolved {
    value: Cell,
    text: String,
    file: String,
    commit: String,
    blob: String,
    col: String,
    row: String,
}

/// The resolver's answer for a slot it refused.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Refused {
    error: String,
}

/// Where one number of a stored text came from.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub slot: String,
    pub value: Cell,
    pub text: String,
    pub file: String,
    pub commit: String,
    pub blob: String,
    pub col: String,
    pub row: String,
}

/// What a step keeps of one field that was written with braces.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Field {
    template: String,
    sources: Vec<Source>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
struct Stored {
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Field>,
    #[serde(skip_serializing_if = "Option::is_none")]
    found: Option<Field>,
}

impl Stored {
    fn of(step: &Map<String, Value>) -> Result<Stored, String> {
        match step.get(KEY) {
            None => Ok(Stored::default()),
            Some(v) => Stored::deserialize(v).map_err(|e| format!("the step's \"{KEY}\" cannot be read: {e}")),
        }
    }

    fn slot(&mut self, field: &str) -> &mut Option<Field> {
        match field {
            "result" => &mut self.result,
            "found" => &mut self.found,
            other => unreachable!("{other} takes no slots"),
        }
    }
}

/// A stored source with the field whose text holds it: a row of `job step sources ID --json`.
#[derive(Serialize, Debug)]
pub struct Listed {
    field: &'static str,
    #[serde(flatten)]
    source: Source,
}

pub fn sources(step: &Map<String, Value>) -> Result<Vec<Listed>, String> {
    let mut stored = Stored::of(step)?;
    let mut all = vec![];
    for field in FIELDS {
        if let Some(f) = stored.slot(field).take() {
            all.extend(f.sources.into_iter().map(|source| Listed { field, source }));
        }
    }
    Ok(all)
}

#[derive(Debug)]
enum Piece {
    Text(String),
    Value(Request),
    /// A marked exception: what it prints.
    Mark(String),
}

/// The marked exception `body` (no braces) stands for, if it is one: the text it prints.
fn mark(body: &str) -> Option<&str> {
    let (kind, rest) = body.split_once(':')?;
    let shown = match kind {
        "count" | "date" | "setting" => Some(rest),
        "paper" => match rest.split('|').collect::<Vec<_>>()[..] {
            [doi, place, value] if !doi.is_empty() && !place.is_empty() => Some(value),
            _ => None,
        },
        _ => None,
    };
    shown.filter(|s| !s.is_empty())
}

/// The value slot `body` (no braces) stands for, if it is one.
fn value_slot(body: &str) -> Option<Request> {
    let mut parts = body.split('|');
    let file = parts.next().filter(|f| !f.is_empty())?;
    let (mut select, mut tag, mut rows, mut col, mut fmt) = (None, None, None, None, None);
    for part in parts {
        let (key, v) = part.split_once('=').filter(|(_, v)| !v.is_empty())?;
        let place = match key {
            "where" if v.contains(':') => &mut select,
            "tag" => &mut tag,
            "rows" => &mut rows,
            "col" => &mut col,
            "fmt" => &mut fmt,
            _ => return None,
        };
        if place.replace(v.to_string()).is_some() {
            return None;
        }
    }
    if select.is_some() == tag.is_some() {
        return None;
    }
    Some(Request { slot: format!("{{{body}}}"), file: file.to_string(), select, tag, rows, col: col?, fmt })
}

/// A field's text as literal pieces (with `{{` and `}}` made one brace) and slots.
fn pieces(text: &str) -> Result<Vec<Piece>, String> {
    let mut out = vec![];
    let mut literal = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        literal.push_str(&rest[..at]);
        let brace = &rest[at..at + 1];
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix(brace) {
            literal.push_str(brace);
            rest = after;
            continue;
        }
        if brace == "}" {
            return Err(format!("unknown slot: a \"}}\" that closes no slot in {text:?} (a literal brace is written {{{{ or }}}})"));
        }
        let Some(end) = rest.find('}') else {
            return Err(format!("unknown slot: a \"{{\" that is not closed in {text:?} (a literal brace is written {{{{ or }}}})"));
        };
        let body = &rest[..end];
        rest = &rest[end + 1..];
        let piece = match (mark(body), value_slot(body)) {
            (Some(shown), _) => Piece::Mark(shown.to_string()),
            (None, Some(request)) => Piece::Value(request),
            (None, None) => {
                return Err(format!("unknown slot {{{body}}}: a slot is {{FILE|where=COL:VALUE (or tag=NAME)|rows=KEY|col=COLUMN|fmt=SPEC}} (rows and fmt optional), {{count:}}, {{date:}}, {{setting:}} or {{paper:DOI|PLACE|VALUE}}"));
            }
        };
        out.push(Piece::Text(std::mem::take(&mut literal)));
        out.push(piece);
    }
    literal.push_str(rest);
    out.push(Piece::Text(literal));
    Ok(out)
}

/// In a project with no switch file: the first thing in `text` that is written as a slot.
fn first_slot(text: &str) -> Option<&str> {
    static SHAPE: OnceLock<Regex> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| Regex::new(r"\{\{|\{(?:count:|date:|setting:|paper:|[^{}]*\|(?:col|where|tag|rows)=)[^{}]*\}").expect("a fixed pattern"));
    shape.find_iter(text).map(|m| m.as_str()).find(|m| *m != "{{")
}

fn shapes() -> &'static [Regex; 6] {
    static SHAPES: OnceLock<[Regex; 6]> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            r"^[0-9]{4}-[0-9]{6}-[0-9a-f]{4}$",                  // job id
            r"^v[0-9]+(\.[0-9]+)*$|^[0-9]+(\.[0-9]+){2,}$",      // version
            r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$|^[0-9]{2}:[0-9]{2}$", // date, time
            r"^(Jan(uary)?|Feb(ruary)?|Mar(ch)?|Apr(il)?|May|June?|July?|Aug(ust)?|Sep(tember)?|Oct(ober)?|Nov(ember)?|Dec(ember)?)$",
            r"^#[0-9]+$|^[123]D$",                               // ordinal with #, dimension word
            r"^[0-9a-fA-F]{7,40}$",                              // commit hash, if it has a letter
        ]
        .map(|p| Regex::new(p).expect("a fixed pattern"))
    })
}

/// A step id or file name: letters, digits and `_ . / -`, a letter first, one of `_ . /`, and no dot between two digits.
fn name(word: &str) -> bool {
    static DECIMAL: OnceLock<Regex> = OnceLock::new();
    word.starts_with(char::is_alphabetic)
        && word.chars().all(|c| c.is_alphanumeric() || "_./-".contains(c))
        && word.contains(['_', '.', '/'])
        && !DECIMAL.get_or_init(|| Regex::new(r"[0-9]\.[0-9]").expect("a fixed pattern")).is_match(word)
}

/// A word without the punctuation around it.
fn trimmed(word: &str) -> &str {
    word.trim_matches(|c| ".,;:()[]\"'\u{201c}\u{201d}\u{2018}\u{2019}".contains(c))
}

fn integer(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())
}

/// Is the word a day of the month with a month name after it.
fn day_month(day: &str, month: Option<&&str>) -> bool {
    integer(day) && day.parse::<u32>().is_ok_and(|d| (1..=31).contains(&d)) && month.is_some_and(|m| shapes()[3].is_match(trimmed(m)))
}

/// Why `text` (its slots already taken out) is refused: it holds a bare number, or a token the rules do not settle.
fn bare_number(text: &str, s: &Switch) -> Option<String> {
    static TICKS: OnceLock<Regex> = OnceLock::new();
    let text = TICKS.get_or_init(|| Regex::new("`[^`]*`").expect("a fixed pattern")).replace_all(text, " ");
    let words: Vec<&str> = text.split_whitespace().collect();
    let [job, version, date, _, ordinal, hex] = shapes();
    let instead = "use a slot, or mark it {count:}, {date:}, {setting:} or {paper:}";
    for (i, word) in words.iter().enumerate() {
        let t = trimmed(word);
        if !t.bytes().any(|b| b.is_ascii_digit()) || s.terms.iter().any(|term| term == t || term == word) {
            continue;
        }
        let id = job.is_match(t) || (hex.is_match(t) && t.bytes().any(|b| b.is_ascii_alphabetic())) || t.contains("://") || (t.starts_with("10.") && t.contains('/'));
        if id || version.is_match(t) || date.is_match(t) || ordinal.is_match(t) {
            continue;
        }
        let before = |n: usize| i.checked_sub(n).map(|j| words[j]);
        // "27 Dec", and the year after it
        let year_of_a_date = t.len() == 4 && integer(t) && before(2).is_some_and(|d| day_month(trimmed(d), before(1).as_ref()));
        if day_month(t, words.get(i + 1)) || year_of_a_date {
            continue;
        }
        let after_noun = before(1).is_some_and(|p| s.nouns.iter().any(|n| n.to_lowercase() == trimmed(p).to_lowercase()));
        if integer(t) && after_noun {
            continue;
        }
        if name(t) {
            continue;
        }
        return Some(format!("bare number \"{t}\": {instead}"));
    }
    None
}

fn ask(dir: &Path, argv: &[String], asked: &[&Request]) -> Result<Vec<Resolved>, String> {
    let name = format!("the resolver {argv:?}");
    let mut input = String::new();
    for q in asked {
        input += &serde_json::to_string(q).map_err(|e| format!("cannot write a slot for {name}: {e}"))?;
        input.push('\n');
    }
    let dir = dir.canonicalize().map_err(|e| format!("{}: {e}", dir.display()))?;
    let program = if argv[0].contains('/') { dir.join(&argv[0]).into_os_string() } else { argv[0].clone().into() };
    let out = proc::run_with_input(Command::new(crate::core::testrun::program(program)?).args(&argv[1..]).current_dir(&dir), input.into_bytes(), Some(LIMIT)).map_err(|e| format!("{name}: {e}"))?;
    let stderr = out.stderr.trim();
    let and_said = if stderr.is_empty() { String::new() } else { format!("; it said: {stderr}") };
    let code = match out.code {
        Some(c @ (0 | 1)) => c,
        Some(c) => return Err(format!("{name} ended with exit {c}{and_said}")),
        None => return Err(format!("{name} was killed by a signal{and_said}")),
    };
    let lines: Vec<&str> = out.stdout.lines().collect();
    if lines.len() != asked.len() {
        return Err(format!("{name} wrote {} lines for {} slot{} (exit {code}){and_said}", lines.len(), asked.len(), if asked.len() == 1 { "" } else { "s" }));
    }
    let (mut good, mut bad) = (vec![], vec![]);
    for (line, q) in lines.iter().zip(asked) {
        let v: Value = serde_json::from_str(line).map_err(|e| format!("{name} wrote a line that is not JSON ({e}): {line}"))?;
        let misshapen = |e: serde_json::Error| format!("{name} wrote a bad line for {}: {e}: {line}", q.slot);
        if v.get("error").is_some() {
            bad.push(format!("{}: {}", q.slot, Refused::deserialize(&v).map_err(misshapen)?.error));
        } else {
            good.push(Resolved::deserialize(&v).map_err(misshapen)?);
        }
    }
    if i32::from(!bad.is_empty()) != code {
        return Err(format!("{name} ended with exit {code} and {} error lines{and_said}", bad.len()));
    }
    if !bad.is_empty() {
        return Err(format!("{name} refused:\n  {}", bad.join("\n  ")));
    }
    Ok(good)
}

/// What one command's `--result` and `--found` become.
#[derive(Default)]
pub struct Trail {
    /// The fields this command gave, each with what the step is to keep of it (None: nothing, it holds no brace).
    given: Vec<(&'static str, Option<Field>)>,
    /// What is printed after the write: each filled text that held a slot, then one line for each number.
    pub report: Vec<String>,
}

impl Trail {
    /// Puts the templates and sources of the fields this command gave on the step, in place of those fields' old ones.
    pub fn keep(&mut self, step: &mut Map<String, Value>) -> Result<(), String> {
        if self.given.is_empty() {
            return Ok(());
        }
        let mut stored = Stored::of(step)?;
        for (field, new) in self.given.drain(..) {
            *stored.slot(field) = new;
        }
        if stored.result.is_none() && stored.found.is_none() {
            step.shift_remove(KEY);
        } else {
            step.insert(KEY.into(), serde_json::to_value(stored).map_err(|e| format!("cannot write \"{KEY}\": {e}"))?);
        }
        Ok(())
    }
}

/// Fills the slots of the `result` and `found` in `new` (the fields a command gives), in place. Nothing is written here; an
/// `Err` is the refusal of the whole command.
pub fn fill(dir: &Path, new: &mut Map<String, Value>) -> Result<Trail, String> {
    let texts: Vec<(&'static str, String)> = FIELDS.into_iter().filter_map(|f| Some((f, new.get(f)?.as_str()?.to_string()))).collect();
    if texts.is_empty() {
        return Ok(Trail::default());
    }
    let Some(switch) = switch(dir)? else {
        if let Some((field, slot)) = texts.iter().find_map(|(f, t)| Some((f, first_slot(t)?))) {
            return Err(format!("--{field} holds the slot {slot}, but this project has no number trail (no {SWITCH})"));
        }
        return Ok(Trail { given: texts.iter().map(|(f, _)| (*f, None)).collect(), report: vec![] });
    };
    let mut parsed = vec![];
    for (field, text) in &texts {
        let p = pieces(text).map_err(|e| format!("--{field}: {e}"))?;
        if switch.refuse {
            let bare: String = p.iter().map(|x| if let Piece::Text(t) = x { t.as_str() } else { " " }).collect();
            if let Some(why) = bare_number(&bare, &switch) {
                return Err(format!("--{field}: {why}"));
            }
        }
        parsed.push((*field, text, p));
    }
    let asked: Vec<&Request> = parsed.iter().flat_map(|(_, _, p)| p).filter_map(|x| if let Piece::Value(q) = x { Some(q) } else { None }).collect();
    let mut answers = if asked.is_empty() { vec![] } else { ask(dir, &switch.resolver, &asked)? }.into_iter();
    let mut trail = Trail::default();
    for (field, template, p) in parsed {
        let (mut filled, mut sources, mut numbers, mut slots) = (String::new(), vec![], vec![], false);
        for piece in p {
            match piece {
                Piece::Text(t) => filled += &t,
                Piece::Mark(shown) => {
                    slots = true;
                    filled += &shown;
                }
                Piece::Value(q) => {
                    slots = true;
                    let a = answers.next().expect("one answer for each slot");
                    filled += &a.text;
                    numbers.push(format!("{}  <-  {}, {}  ({})", a.text, a.col, a.row, a.file));
                    sources.push(Source { slot: q.slot, value: a.value, text: a.text, file: a.file, commit: a.commit, blob: a.blob, col: a.col, row: a.row });
                }
            }
        }
        if slots {
            trail.report.push(filled.clone());
            trail.report.extend(numbers);
        }
        trail.given.push((field, template.contains(['{', '}']).then(|| Field { template: template.clone(), sources })));
        new.insert(field.into(), Value::String(filled));
    }
    Ok(trail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s() -> Switch {
        Switch { resolver: vec!["r".into()], refuse: true, terms: ["X-7", "Widget3"].map(String::from).to_vec(), nouns: ["paper", "step", "PR"].map(String::from).to_vec() }
    }

    /// The contract's list of what must be refused, with the token each refusal names.
    #[test]
    fn numbers_written_by_hand_are_refused() {
        for (text, token) in [
            ("error 0.31 mm", "0.31"), ("9 of 13", "9"), ("about 40 %", "40"), ("3x faster", "3x"), ("1e-5", "1e-5"), ("sigma=2", "sigma=2"),
            ("\u{b1}0.1", "\u{b1}0.1"), ("5-10 MeV", "5-10"), ("top-3", "top-3"),
            // one near miss of each exemption
            ("Widget33", "Widget33"), ("x-7", "x-7"), ("1234567", "1234567"), ("abc12", "abc12"), ("1.29", "1.29"), ("May 3", "3"), ("papers 2", "2"), ("4D", "4D"), ("in 2026", "2026"),
        ] {
            let got = bare_number(text, &s());
            assert!(got.as_ref().is_some_and(|g| g.starts_with(&format!("bare number \"{token}\""))), "{text}: {got:?}");
        }
    }

    #[test]
    fn what_holds_a_digit_and_is_no_bare_number_passes() {
        for text in [
            "X-7 and Widget3.",                                             // terms
            "at 1a2b3c4, job 0101-074937-54f4",                             // commit hash, job id
            "g2_set run3.json results/a1.csv",                              // step id, file names
            "see https://example.org/a2 and 10.1000/abc1, `0.31 mm` there", // URL, DOI, backticks
            "v2 v1.5 1.29.0",                                               // versions
            "2026-12-27 27 Dec, 27 December 2026 at 09:30",                 // dates and times
            "paper 1, (step 3) PR 2717 and #4",                             // ordinal labels
            "1D 2D 3D",                                                     // dimension words
            "three of them",
        ] {
            assert_eq!(bare_number(text, &s()), None, "{text}");
        }
    }

    /// The owner's ruling: a file or step name has only letters, digits and `_ . / -`, starts with a letter and has no dot
    /// between two digits.
    #[test]
    fn a_name_is_told_from_a_number_by_its_first_letter_and_its_dots() {
        for text in ["0.31mm", "sigma=0.5", "1e-5", "2.5x", "10mm/s", "a1.5"] {
            let got = bare_number(text, &s());
            assert!(got.as_ref().is_some_and(|g| g.starts_with(&format!("bare number \"{text}\""))), "{text}: {got:?}");
        }
        for text in ["run3.json", "g2_set", "results/a1.csv", "scan-2/b_1.csv"] {
            assert_eq!(bare_number(text, &s()), None, "{text}");
        }
    }

    /// The owner's ruling: only `. , ; : ( ) [ ]` and quotes are stripped before a token is judged, and a noun matches in
    /// any case.
    #[test]
    fn tokens_are_stripped_and_nouns_match_in_any_case() {
        for text in ["(0.31)", "0.31,", "[0.31];", "'0.31':"] {
            let got = bare_number(text, &s());
            assert!(got.as_ref().is_some_and(|g| g.starts_with("bare number \"0.31\"")), "{text}: {got:?}");
        }
        for text in ["Paper 1", "Step 3", "pr 2717", "(Step: 3)", "\"run3.json\","] {
            assert_eq!(bare_number(text, &s()), None, "{text}");
        }
        // not among the stripped marks
        for (text, token) in [("paper 1?", "1?"), ("{run3.json}", "{run3.json}")] {
            let got = bare_number(text, &s());
            assert!(got.as_ref().is_some_and(|g| g.starts_with(&format!("bare number \"{token}\""))), "{text}: {got:?}");
        }
    }
}
