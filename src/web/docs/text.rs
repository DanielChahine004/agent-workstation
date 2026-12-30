//! A correspondence.md as text: lines, sections, the Waiting items, the agent headings (job.py `doc_lines`, `doc_sections`,
//! `doc_waiting`, `_doc_body`, `chat_heads`).

use super::util::{plain_md, sha1_n};
use serde_json::{json, Map, Value};

/// The lines of a correspondence.md the way the page counts them (line endings matched, byte order mark dropped).
pub fn doc_lines(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n").split('\n').map(String::from).collect()
}

/// The session id of a `<!-- session: ID -->` line.
pub fn session_marker(line: &str) -> Option<String> {
    rx!(r"^<!--[\s\x1c-\x1f]*session:[\s\x1c-\x1f]*([\w-]{1,64})[\s\x1c-\x1f]*-->[\s\x1c-\x1f]*$").captures(line).map(|c| c[1].to_string())
}

/// `(level, title)` of a markdown heading line.
pub fn head_of(line: &str) -> Option<(usize, String)> {
    rx!(r"^(#{1,6})[\s\x1c-\x1f]+(.*)").captures(line).map(|c| (c[1].len(), c[2].to_string()))
}

pub fn is_now_line(line: &str) -> bool {
    rx!(r"^[\s\x1c-\x1f]*(?i:now:)").is_match(line)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    /// The breadcrumb of enclosing headings and the title (` › `; a repeat gets ` (2)`).
    pub key: String,
    pub title: String,
    pub level: usize,
    /// The heading's 0-based line; `end` is exclusive.
    pub line: usize,
    pub end: usize,
    /// A hash of the body (no blanks, no session marker, no `Now:` line).
    pub h: String,
    /// The same hash with the `Now:` line kept.
    pub hn: String,
}

/// The lines that decide whether a section changed: no blanks, no session marker, no `Now:` status line.
pub fn doc_body(l: &[String], s: &Section) -> Vec<String> {
    l[s.line + 1..s.end].iter().filter(|x| !x.trim_matches(crate::core::away::py_space).is_empty() && session_marker(x).is_none() && !is_now_line(x)).map(|x| x.trim_end_matches(crate::core::away::py_space).to_string()).collect()
}

/// Every markdown heading outside a code fence starts a section that ends before the next heading of any level.
pub fn doc_sections(l: &[String]) -> Vec<Section> {
    let mut heads: Vec<(usize, usize, String)> = vec![];
    let mut fence = false;
    for (i, x) in l.iter().enumerate() {
        if x.starts_with("```") {
            fence = !fence;
            continue;
        }
        if !fence {
            if let Some((lv, t)) = head_of(x) {
                heads.push((i, lv, t.trim_matches(crate::core::away::py_space).to_string()));
            }
        }
    }
    let mut out: Vec<Section> = vec![];
    let mut chain: Vec<(usize, String)> = vec![];
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    for (n, (i, lv, title)) in heads.iter().enumerate() {
        while chain.last().is_some_and(|c| c.0 >= *lv) {
            chain.pop();
        }
        chain.push((*lv, title.clone()));
        let mut key = chain.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join(" \u{203a} ");
        let c = seen.entry(key.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            key = format!("{key} ({c})");
        }
        // fallback: the last heading section runs to the end of the file
        let end = heads.get(n + 1).map_or(l.len(), |h| h.0);
        let mut sec = Section { key, title: title.clone(), level: *lv, line: *i, end, h: String::new(), hn: String::new() };
        sec.h = sha1_n(&doc_body(l, &sec).join("\n"), 16);
        let hn: Vec<String> = l[i + 1..end].iter().filter(|x| !x.trim_matches(crate::core::away::py_space).is_empty() && session_marker(x).is_none()).map(|x| x.trim_end_matches(crate::core::away::py_space).to_string()).collect();
        sec.hn = sha1_n(&hn.join("\n"), 16);
        out.push(sec);
    }
    out
}

/// The session marker of a section: the first marker line anywhere in its own text.
pub fn section_session(l: &[String], s: &Section) -> Option<String> {
    l[s.line + 1..s.end].iter().find_map(|x| session_marker(x))
}

const WAIT_CLIP: usize = 240;

/// The items that wait on the user in one correspondence.md: `[{id, project, session, agent, text[, md]}]` in file order. A section
/// titled `Waiting on you` (any heading level, any case) lists them as top-level `- ` bullets; `- [x]` bullets, indented lines and
/// other text are ignored. Under an agent heading (a `## Name` with a `<!-- session: ID -->` line) the items belong to that agent,
/// else to the project. The id is a hash of project, session and text.
pub fn doc_waiting(name: &str, l: &[String], secs: &[Section]) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = vec![];
    let mut seen: std::collections::HashSet<String> = Default::default();
    for (n, s) in secs.iter().enumerate() {
        if !rx!(r"^(?i:waiting on you:?)$").is_match(s.title.trim_matches(crate::core::away::py_space)) {
            continue;
        }
        let (mut sid, mut agent): (Option<String>, Option<String>) = (None, None);
        let mut lv = s.level;
        for a in secs[..n].iter().rev() {
            if a.level >= lv {
                continue;
            }
            lv = a.level;
            if let Some(m) = section_session(l, a) {
                sid = Some(m);
                agent = Some(plain_md(&a.title));
                break;
            }
        }
        for ln in &l[s.line + 1..s.end] {
            let Some(rest) = ln.strip_prefix("- ") else { continue };
            // `- [x]` and `- [X]` are done: only `- [ ] ` may be dropped from the front
            if rest.starts_with("[x]") || rest.starts_with("[X]") {
                continue;
            }
            // fallback: an item without a checkbox mark is its whole text
            let src = rest.strip_prefix("[ ] ").unwrap_or(rest);
            let mut t = plain_md(src);
            if t.is_empty() {
                continue;
            }
            if t.chars().count() > WAIT_CLIP {
                t = format!("{}\u{2026}", t.chars().take(WAIT_CLIP - 1).collect::<String>().trim_end_matches(crate::core::away::py_space));
            }
            // fallback: an item under no agent heading has an empty session in its id, as Python
            let id = sha1_n(&format!("{name}\0{}\0{t}", sid.as_deref().unwrap_or("")), 12);
            if seen.insert(id.clone()) {
                let mut w = Map::new();
                w.insert("id".into(), json!(id));
                w.insert("project".into(), json!(name));
                w.insert("session".into(), json!(sid));
                w.insert("agent".into(), json!(agent));
                w.insert("text".into(), json!(t));
                if src.contains("](") {
                    // plain text loses a link's target: the page links the file from the markdown
                    w.insert("md".into(), json!(src));
                }
                out.push(w);
            }
        }
    }
    out
}

/// One agent heading of a correspondence.md (job.py `chat_heads`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentHead {
    /// The session id, else `t:` and the title.
    pub hkey: String,
    pub key: String,
    pub title: String,
    pub sid: Option<String>,
    pub now: Option<String>,
    /// `file -> (caption, section key)`, in order of appearance.
    pub imgs: Vec<(String, (String, String))>,
}

/// The caption of the picture linked on line `i`: the emphasised line under it (the correspondence format), else its alt text; plain
/// words, without the leading `name:` the format puts first.
fn chat_caption(l: &[String], i: usize, alt: &str, f: &str) -> String {
    // fallback: a picture with no text below it has no caption line
    let nxt = l[i + 1..(i + 3).min(l.len())].iter().map(|x| x.trim_matches(crate::core::away::py_space)).find(|x| !x.is_empty()).unwrap_or("");
    let cap = if nxt.starts_with(['*', '_']) { plain_md(nxt) } else { plain_md(alt) };
    let stem = &f[..f.len() - ext_of(f).len()];
    // compiles-each-call: the pattern holds the picture's file name
    let re = regex::Regex::new(&format!(r"^{}\s*:\s*", regex::escape(stem))).expect("an escaped stem is a pattern");
    re.replace(&cap, "").into_owned()
}

/// The file extension (with dot, lower case) as `os.path.splitext` gives it.
pub fn ext_of(f: &str) -> String {
    let base = f.rsplit('/').next().expect("a split has a first piece");
    match base.rfind('.') {
        Some(i) if i > 0 && base[..i].chars().any(|c| c != '.') => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// The photo and viewer types served from `plan/`.
pub const DOC_TYPES: [(&str, &str); 7] = [
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".svg", "image/svg+xml"),
    (".html", "text/html; charset=utf-8"),
];

pub fn doc_type(ext: &str) -> Option<&'static str> {
    DOC_TYPES.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// The agent headings of one correspondence.md, in file order. An agent heading has a `<!-- session: ID -->` line right under it or a
/// `Now:` line in its own text; it covers its deeper sub-sections that are not agent headings themselves.
pub fn chat_heads(l: &[String], secs: &[Section]) -> Vec<AgentHead> {
    let sid_of = |s: &Section| l.get(s.line + 1).and_then(|x| session_marker(x));
    let now_of = |s: &Section| l[s.line + 1..s.end].iter().find(|x| is_now_line(x)).cloned();
    let mut out = vec![];
    for (n, s) in secs.iter().enumerate() {
        let (sid, now) = (sid_of(s), now_of(s));
        if sid.is_none() && now.is_none() {
            continue;
        }
        let mut mine = vec![s];
        for x in &secs[n + 1..] {
            if x.level <= s.level {
                break;
            }
            if sid_of(x).is_none() && now_of(x).is_none() {
                mine.push(x);
            }
        }
        let mut imgs: Vec<(String, (String, String))> = vec![];
        for x in mine {
            for i in x.line + 1..x.end {
                for c in rx!(r"(`[^`]+`)|!\[([^\]]*)\]\(plan/([^()/\s\x1c-\x1f]+)\)").captures_iter(&l[i]) {
                    let Some(f) = c.get(3) else { continue };
                    let f = super::util::unquote_lossy(f.as_str());
                    if !f.is_empty() && !imgs.iter().any(|(k, _)| *k == f) && !f.starts_with('.') && doc_type(&ext_of(&f)).is_some() {
                        // fallback: an image with no alt text has an empty alt
                        let alt = c.get(2).map_or("", |m| m.as_str());
                        imgs.push((f.clone(), (chat_caption(l, i, alt, &f), x.key.clone())));
                    }
                }
            }
        }
        let title = plain_md(&s.title);
        out.push(AgentHead {
            // fallback: a heading with no session id is keyed by its title, as Python
            hkey: sid.clone().unwrap_or_else(|| format!("t:{title}")),
            key: s.key.clone(),
            title,
            sid,
            now: now.map(|n| plain_md(rx!(r"^[\s\x1c-\x1f]*(?i:now:)[\s\x1c-\x1f]*").replace(&n, "").as_ref())),
            imgs,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALPHA: &str = "# Alpha project\n\n## Alpha session\n<!-- session: 00000000-0000-4000-8000-0000000000a1 -->\nNow: checking the made-up widget; one run left.\n\n### Widget error falls with more samples\n\n![widget](plan/widget.png)\n\nwidget.png: error against sample count, made-up numbers.\n\n### Waiting on you\n\n- Approve the made-up widget design.\n\n- [ ] Task one, made up.\n- [x] Task two, made up.\n  - done with a made-up note.\n";

    #[test]
    fn sections_keys_and_hashes_as_python() {
        // expected values from running job.py doc_sections / doc_waiting (commit 366f830) on this text
        let l = doc_lines(ALPHA);
        let s = doc_sections(&l);
        let got: Vec<(&str, usize, usize, usize, &str)> = s.iter().map(|x| (x.key.as_str(), x.level, x.line, x.end, x.h.as_str())).collect();
        assert_eq!(
            got,
            [
                ("Alpha project", 1, 0, 2, "da39a3ee5e6b4b0d"),
                ("Alpha project \u{203a} Alpha session", 2, 2, 6, "da39a3ee5e6b4b0d"),
                ("Alpha project \u{203a} Alpha session \u{203a} Widget error falls with more samples", 3, 6, 12, "48121e2eb020a077"),
                ("Alpha project \u{203a} Alpha session \u{203a} Waiting on you", 3, 12, 20, "e9ac2a0762b99ca6"),
            ]
        );
        // the hash with the Now line kept (Python's `hn`) differs from `h` only for the section that holds it
        assert_eq!((s[1].hn.as_str(), s[2].hn.as_str()), ("f8e8f781efc3e063", "48121e2eb020a077"));
        let w = doc_waiting("alpha", &l, &s);
        let got: Vec<(String, String, String)> = w.iter().map(|m| (m["id"].as_str().unwrap().into(), m["text"].as_str().unwrap().into(), m["agent"].as_str().unwrap().into())).collect();
        assert_eq!(got, [("c068e341c866".into(), "Approve the made-up widget design.".into(), "Alpha session".into()), ("a53add28db7e".into(), "Task one, made up.".into(), "Alpha session".into())]);
    }

    #[test]
    fn unit_separator_characters_are_white_space_as_in_python() {
        // expected values from running job.py doc_waiting (366f830) on this text: \x1f counts for `\s` and `strip()`
        let text = "# P\n## S\n<!-- session: 00000000-0000-4000-8000-0000000000a1 -->\n\x1fNow: unit sep now\n### Waiting on you\n- a\x1fb   c\n";
        let l = doc_lines(text);
        let s = doc_sections(&l);
        let w = doc_waiting("p", &l, &s);
        assert_eq!((w[0]["id"].as_str().unwrap(), w[0]["text"].as_str().unwrap()), ("5ce5d45082cf", "a b c"));
        assert_eq!(chat_heads(&l, &s)[0].now.as_deref(), Some("unit sep now"));
        assert!(is_now_line("\x1fnow: x"));
    }

    #[test]
    fn a_fence_hides_headings_a_repeat_gets_a_number_and_a_long_item_is_clipped() {
        let long = "x".repeat(300);
        let text = format!("# T\n```\n## not a heading\n```\n## A\n### Waiting on you:\n- [X] done\n- {long}\n- [link](plan/a.md) and **bold**\n## A\n");
        let l = doc_lines(&text);
        let s = doc_sections(&l);
        assert_eq!(s.iter().map(|x| x.key.as_str()).collect::<Vec<_>>(), ["T", "T \u{203a} A", "T \u{203a} A \u{203a} Waiting on you:", "T \u{203a} A (2)"]);
        let w = doc_waiting("p", &l, &s);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0]["text"].as_str().unwrap().chars().count(), 240);
        assert!(w[0]["text"].as_str().unwrap().ends_with('\u{2026}'));
        assert_eq!(w[1]["text"], "link and bold");
        assert_eq!(w[1]["md"], "[link](plan/a.md) and **bold**");
        assert!(w[0]["session"].is_null());
    }

    #[test]
    fn agent_headings_with_their_pictures() {
        let l = doc_lines(ALPHA);
        let h = chat_heads(&l, &doc_sections(&l));
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].hkey, "00000000-0000-4000-8000-0000000000a1");
        assert_eq!(h[0].now.as_deref(), Some("checking the made-up widget; one run left."));
        // the line under the picture does not start with an emphasis mark, so the alt text is the caption
        assert_eq!(h[0].imgs, [("widget.png".to_string(), ("widget".to_string(), "Alpha project \u{203a} Alpha session \u{203a} Widget error falls with more samples".to_string()))]);
    }

    #[test]
    fn splitext() {
        assert_eq!(ext_of("a.PNG"), ".png");
        assert_eq!(ext_of(".hidden"), "");
        assert_eq!(ext_of("a.tar.gz"), ".gz");
        assert_eq!(ext_of("noext"), "");
    }
}
