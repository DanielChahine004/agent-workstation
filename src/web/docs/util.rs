//! Small helpers of the docs part, each a port of the Python it stands for (`hashlib.sha256`, `json.dumps`, `repr`, `format(x, "g")`,
//! `glob.glob`, `urllib.parse.quote`, `fnmatch`, `_plain_md`).

use crate::core::Error;
use regex::Regex;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- SHA-256 (Python's `hashlib.sha256`; the doc version of a file)

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74,
    0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d,
    0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e,
    0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5,
    0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// The SHA-256 of `data` as 64 hex digits.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// `sha1(text)` as hex, cut to `n` digits (`hashlib.sha1(...).hexdigest()[:n]`).
pub fn sha1_n(text: &str, n: usize) -> String {
    crate::web::assets::sha1_hex(&[text.as_bytes()])[..n].to_string()
}

// ---------------------------------------------------------------- Python text forms

/// `json.dumps(v)` with Python's defaults: `", "` and `": "` separators, non-ASCII escaped, numbers as Python writes them. Used where a
/// hash of the text persists or is compared (the chat version, the spec item hash).
pub fn py_dumps(v: &Value, sort_keys: bool) -> String {
    let mut out = String::new();
    dumps_into(v, sort_keys, (", ", ": "), &mut out);
    out
}

/// `json.dumps(v, separators=(",", ":"))`: the compact form (the upstream ledger body and its version).
pub fn py_dumps_compact(v: &Value) -> String {
    let mut out = String::new();
    dumps_into(v, false, (",", ":"), &mut out);
    out
}

/// A parsed JSON number as Python prints it: an integer as its digits, any other number as `repr(float)` (`1e3` -> `1000.0`,
/// `1e16` -> `1e+16`, `1e-5` -> `1e-05`). The server keeps numbers as written (`arbitrary_precision`), Python does not.
pub fn py_number(n: &serde_json::Number) -> String {
    let t = n.to_string();
    if !t.contains(['.', 'e', 'E']) {
        // an integer: Python has no negative zero among ints
        return if t == "-0" { "0".into() } else { t };
    }
    let x: f64 = t.parse().expect("a JSON number is a float");
    if x.is_infinite() {
        // Python's float() of such a text is inf, which json.dumps writes as Infinity
        return if x < 0.0 { "-Infinity".into() } else { "Infinity".into() };
    }
    let d = format!("{x:?}");
    match d.split_once('e') {
        // Rust writes 1e16 and 1e-5, Python 1e+16 and 1e-05
        Some((m, e)) => {
            let (sign, digits) = match e.strip_prefix('-') {
                Some(d) => ("-", d),
                None => ("+", e),
            };
            format!("{m}e{sign}{digits:0>2}")
        }
        None => d,
    }
}

fn dumps_into(v: &Value, sort: bool, seps: (&str, &str), out: &mut String) {
    match v {
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(seps.0);
                }
                dumps_into(x, sort, seps, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            let mut keys: Vec<&String> = m.keys().collect();
            if sort {
                keys.sort();
            }
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(seps.0);
                }
                out.push_str(&crate::core::pyjson::ascii_escape(&serde_json::to_string(k).expect("a string serialises")));
                out.push_str(seps.1);
                dumps_into(&m[*k], sort, seps, out);
            }
            out.push('}');
        }
        Value::Number(n) => out.push_str(&py_number(n)),
        other => out.push_str(&crate::core::pyjson::ascii_escape(&serde_json::to_string(other).expect("a JSON scalar serialises"))),
    }
}

/// `repr(x)` of a parsed JSON value, as Python prints it in a message.
pub fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => crate::web::pyurl::py_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr_value).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, x)| format!("{}: {}", crate::web::pyurl::py_repr(k), py_repr_value(x))).collect::<Vec<_>>().join(", ")),
    }
}

/// `format(x, ".{prec}g")` (`prec` 0 counts as 1), as Python prints a metric value or a target.
pub fn fmt_g(x: f64, prec: usize) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".into() } else { "inf".into() };
    }
    let p = prec.max(1);
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{:.*e}", p - 1, x);
    let (mant, exp) = sci.split_once('e').expect("exponent form has an e");
    let exp: i32 = exp.parse().expect("exponent is a whole number");
    if exp < -4 || exp >= p as i32 {
        let mant = if mant.contains('.') { mant.trim_end_matches('0').trim_end_matches('.') } else { mant };
        format!("{mant}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        let fixed = format!("{:.*}", (p as i32 - 1 - exp) as usize, x);
        if fixed.contains('.') {
            fixed.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            fixed
        }
    }
}

/// `urllib.parse.quote(s, safe="")`.
pub fn quote_all(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urllib.parse.unquote` of a path segment as bytes: `%XX` decoded, no `+` rule.
pub fn unquote_bytes(seg: &str) -> Vec<u8> {
    let b = seg.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            out.push(u8::from_str_radix(&seg[i + 1..i + 3], 16).expect("two hex digits"));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// `urllib.parse.unquote(seg, errors="strict")`: None if the decoded bytes are not UTF-8.
pub fn unquote_strict(seg: &str) -> Option<String> {
    // fallback: bytes that are not UTF-8 make the segment unusable, as Python strict decoding
    String::from_utf8(unquote_bytes(seg)).ok()
}

/// `urllib.parse.unquote(seg)`: bytes that are not UTF-8 become U+FFFD.
pub fn unquote_lossy(seg: &str) -> String {
    String::from_utf8_lossy(&unquote_bytes(seg)).into_owned()
}

/// `str.isprintable()` for the names a request can hold: no control, format or separator character other than a plain space.
pub fn is_printable(s: &str) -> bool {
    s.chars().all(|c| c == ' ' || (!c.is_control() && !c.is_whitespace() && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}')))
}

/// An I/O error as Python's `e.strerror` words it (no "(os error N)" tail).
pub fn strerror(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// One bullet's markdown cut down to plain text: links keep their label, emphasis, code ticks and HTML tags go, spaces collapse.
pub fn plain_md(x: &str) -> String {
    let x = rx!(r"!\[([^\]]*)\]\([^)]*\)").replace_all(x, "${1}");
    let x = rx!(r"\[([^\]]*)\]\([^)]*\)").replace_all(&x, "${1}");
    let x = rx!(r"<[^>]*>").replace_all(&x, "");
    let x = rx!(r"(\*\*|__|\*|`|~~)").replace_all(&x, "");
    rx!(r"[\s\x1c-\x1f]+").replace_all(&x, " ").trim_matches(crate::core::away::py_space).to_string()
}

/// `fnmatch.fnmatchcase` for the patterns of the file refusals: `*` and `?` only.
pub fn fnmatch(pat: &str, s: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), s.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) && p[pi] != '*' {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        // fallback: a pattern with no star and a mismatch fails the match
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------------- glob

fn segment_regex(seg: &str) -> Result<Regex, Error> {
    let mut re = String::from("^");
    let cs: Vec<char> = seg.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        match cs[i] {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => match cs[i + 1..].iter().position(|c| *c == ']').filter(|n| *n > 0) {
                Some(n) => {
                    let body: String = cs[i + 1..i + 1 + n].iter().collect();
                    let body = match body.strip_prefix('!') {
                        Some(r) => format!("^{}", r.replace('\\', "\\\\")),
                        None => body.replace('\\', "\\\\"),
                    };
                    re.push_str(&format!("[{body}]"));
                    i += n + 1;
                }
                None => re.push_str("\\["),
            },
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    // compiles-each-call: the pattern holds a configured glob segment
    Regex::new(&re).map_err(|e| Error::Other(format!("glob segment {seg:?}: {e}")))
}

fn has_magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

fn walk_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Error> {
    out.push(dir.to_path_buf());
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        // fallback: a folder that vanished or cannot be listed has no matches below it, as Python's glob
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotADirectory) => return Ok(()),
        Err(e) => return Err(Error::io("list", dir, e)),
    };
    for e in rd {
        let e = e.map_err(|e| Error::io("list", dir, e))?;
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if e.path().is_dir() {
            walk_dirs(&e.path(), out)?;
        }
    }
    Ok(())
}

/// `glob.glob(os.path.join(root, pattern), recursive=True)`: every file and folder matching, hidden names only by a pattern that
/// starts with a dot; `**` as a whole segment is any number of folders.
pub fn glob_paths(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, Error> {
    let full = root.join(pattern);
    let comps: Vec<String> = full.to_string_lossy().split('/').map(String::from).collect();
    let mut cur: Vec<PathBuf> = vec![PathBuf::from(if full.is_absolute() { "/" } else { "." })];
    let mut first = full.is_absolute();
    for (n, seg) in comps.iter().enumerate() {
        if seg.is_empty() {
            continue;
        }
        if first && n == 0 {
            first = false;
        }
        let last = n + 1 == comps.len();
        let mut next: Vec<PathBuf> = vec![];
        if seg == "**" {
            for d in &cur {
                let mut all = vec![];
                walk_dirs(d, &mut all)?;
                if last {
                    // a trailing `**` is every file and folder below, and the folder itself
                    for dd in &all {
                        let rd = match std::fs::read_dir(dd) {
                            Ok(r) => r,
                            // fallback: a folder that vanished while listed has nothing below it
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => return Err(Error::io("list", dd, e)),
                        };
                        for e in rd {
                            let e = e.map_err(|e| Error::io("list", dd, e))?;
                            if !e.file_name().to_string_lossy().starts_with('.') {
                                next.push(e.path());
                            }
                        }
                    }
                    next.push(d.clone());
                } else {
                    next.extend(all);
                }
            }
        } else if has_magic(seg) {
            let re = segment_regex(seg)?;
            for d in &cur {
                let rd = match std::fs::read_dir(d) {
                    Ok(r) => r,
                    // fallback: a folder that vanished or cannot be listed has no matches, as Python's glob
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotADirectory) => continue,
                    Err(e) => return Err(Error::io("list", d, e)),
                };
                for e in rd {
                    let e = e.map_err(|e| Error::io("list", d, e))?;
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') && !seg.starts_with('.') {
                        continue;
                    }
                    if re.is_match(&name) {
                        next.push(e.path());
                    }
                }
            }
        } else {
            for d in &cur {
                let p = d.join(seg);
                // fallback: a path that cannot be looked at does not match the glob, as Python's glob
                if std::fs::symlink_metadata(&p).is_ok() {
                    next.push(p);
                }
            }
        }
        cur = next;
        cur.sort();
        cur.dedup();
    }
    // fallback: a path not under the start folder is kept whole
    Ok(cur.into_iter().map(|p| p.strip_prefix(".").map(Path::to_path_buf).unwrap_or(p)).collect())
}

// ---------------------------------------------------------------- running a command with a time limit

/// What a command printed and how it ended.
pub struct Ran {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run `cmd` (its pipes are set here), kill it (its whole process group when `group`) after `limit`. `Ok(None)` is a timeout.
pub fn run_limited(cmd: Command, limit: Duration, group: bool) -> std::io::Result<Option<Ran>> {
    run_with_input(cmd, limit, group, None)
}

/// [`run_limited`] with `input` on the command's standard input.
pub fn run_with_input(mut cmd: Command, limit: Duration, group: bool, input: Option<&[u8]>) -> std::io::Result<Option<Ran>> {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    if group {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let feed = child.stdin.take().zip(input).map(|(mut w, data)| {
        let data = data.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            // a command that exits before reading its input closes the pipe: its own exit status says what went wrong
            match w.write_all(&data) {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                other => other,
            }
        })
    });
    let drain = |mut r: Box<dyn Read + Send>| std::thread::spawn(move || {
        let mut v = vec![];
        r.read_to_end(&mut v).map(|_| v)
    });
    let out = drain(Box::new(child.stdout.take().expect("piped")));
    let err = drain(Box::new(child.stderr.take().expect("piped")));
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if t0.elapsed() >= limit {
            break None;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if status.is_none() {
        if group {
            rustix::process::kill_process_group(rustix::process::Pid::from_child(&child), rustix::process::Signal::KILL)?;
        } else {
            child.kill()?;
        }
        child.wait()?;
    }
    let join = |h: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| h.join().expect("a pipe reader does not panic");
    let (stdout, stderr) = (join(out)?, join(err)?);
    if let Some(f) = feed {
        f.join().expect("the input writer does not panic")?;
    }
    Ok(status.map(|s| Ran { code: s.code(), stdout, stderr }))
}

#[cfg(test)]
mod tests {

    #[test]
    fn numbers_and_compact_text_as_pythons_json_dumps() {
        // expected values from Python 3: json.dumps(json.loads(text)) for each number, and the ledger body below
        for (text, want) in [("1e3", "1000.0"), ("1e16", "1e+16"), ("1e-5", "1e-05"), ("0.0001", "0.0001"), ("-0", "0"), ("1.5", "1.5"), ("12345678901234567890", "12345678901234567890"),
                             ("1E400", "Infinity"), ("100.0", "100.0"), ("-0.0", "-0.0"), ("1e22", "1e+22"), ("123456789.123456789", "123456789.12345679")] {
            let v: Value = serde_json::from_str(text).unwrap();
            assert_eq!(py_dumps(&v, false), want, "{text}");
        }
        let doc: Value = serde_json::from_str("{\"entries\":[{\"t\":\"caf\u{e9} \u{2014} x\",\"n\":1e3}]}").unwrap();
        assert_eq!(py_dumps_compact(&doc), "{\"entries\":[{\"t\":\"caf\\u00e9 \\u2014 x\",\"n\":1000.0}]}");
        assert_eq!(crate::web::assets::sha1_hex(&[py_dumps_compact(&doc).as_bytes()])[..16].to_string(), "abcb4a2215b7c194", "the version the reviewer measured for Python");
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn sha256_known_vectors() {
        // NIST FIPS 180-2 examples; the third is Python's hashlib.sha256(b"a"*1000).hexdigest()
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(sha256_hex(&[b'a'; 1000]), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
    }

    #[test]
    fn g_format_as_python() {
        // expected values from Python 3: format(x, ".4g") and format(x, "g")
        for (x, p, want) in [(3.0, 4, "3"), (0.0123456, 4, "0.01235"), (123456.0, 4, "1.235e+05"), (1e-5, 4, "1e-05"), (5.0, 6, "5"), (0.5, 6, "0.5"), (1234567.0, 6, "1.23457e+06"), (-2.5, 4, "-2.5"), (100.0, 4, "100"), (0.0, 4, "0"), (99999.0, 4, "1e+05")] {
            assert_eq!(fmt_g(x, p), want, "{x} .{p}g");
        }
    }

    #[test]
    fn dumps_as_python() {
        // json.dumps([8, [["a", None]]]) and json.dumps({"b": 1, "a": "é"}, sort_keys=True)
        assert_eq!(py_dumps(&json!([8, [["a", null]]]), false), "[8, [[\"a\", null]]]");
        assert_eq!(py_dumps(&json!({"b": 1, "a": "é"}), true), "{\"a\": \"\\u00e9\", \"b\": 1}");
    }

    #[test]
    fn quote_and_unquote() {
        assert_eq!(quote_all("a b/ü.csv"), "a%20b%2F%C3%BC.csv");
        assert_eq!(unquote_strict("a%20b%2F+%C3%BC").as_deref(), Some("a b/+ü"));
        assert_eq!(unquote_strict("%ff"), None);
        assert_eq!(unquote_strict("100%"), Some("100%".into()));
    }

    #[test]
    fn plain_markdown_as_python() {
        assert_eq!(plain_md("see [the **plan**](plan/x.md) and ![fig](plan/a.png), `code` <b>x</b>   done"), "see the plan and fig, code x done");
    }

    #[test]
    fn fnmatch_cases() {
        assert!(fnmatch("*token*", "my_token.txt"));
        assert!(fnmatch(".env*", ".env.local"));
        assert!(fnmatch("id_*", "id_rsa"));
        assert!(!fnmatch("id_*", "grid_x"));
        assert!(fnmatch("a?c", "abc"));
        assert!(!fnmatch("*.key", "key.txt"));
    }

    #[test]
    fn glob_matches_what_python_glob_does() {
        let d = crate::core::testutil::scratch("docs-glob");
        for f in ["a/x.json", "a/b/y.json", "a/.h/z.json", "m.json", ".hid.json"] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "{}").unwrap();
        }
        let names = |pat: &str| -> Vec<String> { glob_paths(&d, pat).unwrap().iter().map(|p| p.strip_prefix(&d).unwrap().display().to_string()).collect() };
        // expected from Python 3 glob.glob(..., recursive=True) on the same tree
        assert_eq!(names("*.json"), ["m.json"]);
        assert_eq!(names("a/**/*.json"), ["a/b/y.json", "a/x.json"]);
        assert_eq!(names("**/*.json"), ["a/b/y.json", "a/x.json", "m.json"]);
        assert_eq!(names("a/x.json"), ["a/x.json"]);
        assert_eq!(names(".*.json"), [".hid.json"]);
        assert!(names("nothing/*.json").is_empty());
    }

    #[test]
    fn a_command_that_runs_too_long_is_killed_with_its_group() {
        let mut c = Command::new("bash");
        c.args(["-c", "sleep 30 & sleep 30"]);
        let t0 = Instant::now();
        assert!(run_limited(c, Duration::from_millis(300), true).unwrap().is_none());
        assert!(t0.elapsed() < Duration::from_secs(10));
        let mut c = Command::new("bash");
        c.args(["-c", "echo hi; echo err >&2; exit 3"]);
        let r = run_limited(c, Duration::from_secs(10), true).unwrap().unwrap();
        assert_eq!((r.code, r.stdout, r.stderr), (Some(3), b"hi\n".to_vec(), b"err\n".to_vec()));
    }
}
