//! Versions (the Versions page, `job use`, `job update`): what a release is, how the releases of the main repository and of the
//! forks line up, which version this binary is, and the format number of the state folder. No network and no restart here.

use super::state::{write_atomic, Mode};
use super::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// The format of the state folder this binary reads and writes. A binary refuses a state folder of a higher number
/// ([`check_format`]). Raise it only together with a change that older binaries cannot read.
pub const STATE_FORMAT: u32 = 1;

// ---------------------------------------------------------------------------------------------------- names

/// `OWNER/REPO` as GitHub spells them.
pub fn valid_repo(s: &str) -> bool {
    let ok = |p: &str| !p.is_empty() && p.len() <= 100 && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    // an owner never starts with `_` on GitHub, and `_local` is the folder of source builds
    s.split_once('/').is_some_and(|(o, r)| ok(o) && ok(r) && !o.starts_with('_'))
}

/// A release tag as a folder name: letters, digits and `-_.+`, not empty, not starting with `.`.
pub fn valid_tag(t: &str) -> bool {
    !t.is_empty() && t.len() <= 100 && !t.starts_with('.') && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
}

/// The asset a release carries for this machine: `job-<arch>-<os>`.
pub fn asset_name(os: &str, arch: &str) -> Result<String> {
    let os = match os {
        "linux" => "linux",
        "macos" | "darwin" => "darwin",
        o => return Err(Error::Other(format!("no release build for the operating system {o:?} (Linux and macOS only)"))),
    };
    let arch = match arch {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        a => return Err(Error::Other(format!("no release build for the processor {a:?} (x86_64 and aarch64 only)"))),
    };
    Ok(format!("job-{arch}-{os}"))
}

/// The asset name of the machine this runs on.
pub fn this_asset() -> Result<String> {
    asset_name(std::env::consts::OS, std::env::consts::ARCH)
}

// ---------------------------------------------------------------------------------------------------- sha-256

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of `data` as 64 lowercase hex digits.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (a, b) in h.iter_mut().zip(v) {
            *a = a.wrapping_add(b);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// The checksum in a `.sha256` file: its first word, 64 hex digits (`sha256sum` and `shasum -a 256` write `<hex>  <name>`).
pub fn checksum_in(text: &str) -> Result<String> {
    let w = text.split_whitespace().next().unwrap_or("");  // fallback: an empty file gives an empty word that the check below refuses
    if w.len() == 64 && w.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(w.to_ascii_lowercase())
    } else {
        Err(Error::Other(format!("the checksum file holds no SHA-256 (its first word is {w:?})")))
    }
}

// ---------------------------------------------------------------------------------------------------- tags

/// `v1.2.3` or `v1.2.3-lab.1` (the `v` is optional).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Semver {
    pub core: (u64, u64, u64),
    pub pre: Option<String>,
}

impl Semver {
    pub fn parse(tag: &str) -> Option<Semver> {
        let t = tag.strip_prefix('v').unwrap_or(tag);  // fallback: a tag without the v is read as it is
        let (core, pre) = match t.split_once(['-', '+']) {
            Some((c, _)) => (c, Some(t[c.len() + 1..].to_string())),
            None => (t, None),
        };
        let mut it = core.split('.');
        let n = |s: Option<&str>| s.filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())).and_then(|s| s.parse::<u64>().ok());  // fallback: a part that is not a number makes the tag no version, which callers see as none
        let (a, b, c) = (n(it.next())?, n(it.next())?, n(it.next())?);
        if it.next().is_some() {
            return None;
        }
        Some(Semver { core: (a, b, c), pre })
    }
}

impl Ord for Semver {
    fn cmp(&self, o: &Self) -> Ordering {
        self.core.cmp(&o.core).then_with(|| match (&self.pre, &o.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => pre_cmp(a, b),
        })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Pre-release parts compared as semver does: numbers by value, below words; words as text; fewer parts first.
fn pre_cmp(a: &str, b: &str) -> Ordering {
    let (pa, pb): (Vec<&str>, Vec<&str>) = (a.split(['.', '-']).collect(), b.split(['.', '-']).collect());
    for (x, y) in pa.iter().zip(&pb) {
        let o = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(i), Ok(j)) => i.cmp(&j),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    pa.len().cmp(&pb.len())
}

/// Tags newest first; a tag that is not a version sorts below every version.
fn tag_order(a: &Release, b: &Release) -> Ordering {
    match (Semver::parse(&a.tag), Semver::parse(&b.tag)) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => b.date.cmp(&a.date),
    }
}

// ---------------------------------------------------------------------------------------------------- releases

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub url: String,
}

/// One GitHub release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// `OWNER/REPO` it was published in.
    pub repo: String,
    pub tag: String,
    /// `YYYY-MM-DD`.
    pub date: String,
    /// The first line of its notes: what it added.
    pub line: String,
    /// All its notes (the fork rule reads `Based on vX` from them).
    pub notes: String,
    pub prerelease: bool,
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// The first line of the notes that says something: not blank, not a heading ("## What's Changed"), without list marks, and without
/// GitHub's trailing "by @user in <link>".
pub fn first_line(notes: &str) -> String {
    for l in notes.lines() {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("**Full Changelog**") {
            continue;
        }
        let t = t.trim_start_matches(['*', '-', ' ']).trim();
        let t = match t.rfind(" by @") {
            Some(i) if t[i..].contains(" in http") => &t[..i],
            _ => t,
        };
        return t.to_string();
    }
    String::new()
}

/// The releases of one repository from the GitHub API's answer (`GET /repos/OWNER/REPO/releases`). Drafts are left out.
pub fn parse_releases(repo: &str, json: &str) -> Result<Vec<Release>> {
    let v: Value = serde_json::from_str(json).map_err(|e| Error::Other(format!("the releases of {repo}: not JSON: {e}")))?;
    let list = v.as_array().ok_or_else(|| Error::Other(format!("the releases of {repo}: expected a list, got {}", json.chars().take(120).collect::<String>())))?;
    let mut out = vec![];
    for r in list {
        if r["draft"].as_bool() == Some(true) {
            continue;
        }
        let tag = r["tag_name"].as_str().ok_or_else(|| Error::Other(format!("a release of {repo} has no tag_name")))?;
        if !valid_tag(tag) {
            return Err(Error::Other(format!("a release of {repo} has the tag {tag:?}, which cannot be a folder name")));
        }
        let when = r["published_at"].as_str().or(r["created_at"].as_str()).ok_or_else(|| Error::Other(format!("release {tag} of {repo} has no date")))?;
        let notes = r["body"].as_str().unwrap_or("").to_string(); // fallback: a release with no notes has an empty line
        let assets = r["assets"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| Some(Asset { name: x["name"].as_str()?.to_string(), url: x["browser_download_url"].as_str()?.to_string() })).collect())
            .unwrap_or_default(); // fallback: a release with no assets list has none
        out.push(Release { repo: repo.to_string(), tag: tag.to_string(), date: when.chars().take(10).collect(), line: first_line(&notes), notes, prerelease: r["prerelease"].as_bool() == Some(true), assets });
    }
    out.sort_by(tag_order);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------- lineage

/// One row of the lineage: a main release, or a fork release attached below the main tag it is based on.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub release: Release,
    pub fork: bool,
    /// The main tag a fork release is attached to; none for a main release and for a fork release whose base is unknown.
    pub base: Option<String>,
}

/// The main tag a fork release is based on: the highest main tag that is a prefix of its tag (`v0.3.0-lab.1` -> `v0.3.0`; the
/// tag ends there or goes on with `-` or `+`), else the tag its notes name (`Based on v0.3.0`) when the main line has it.
pub fn base_of(fork: &Release, main: &[Release]) -> Option<String> {
    let prefix = main
        .iter()
        .filter(|m| fork.tag.starts_with(&m.tag) && matches!(fork.tag[m.tag.len()..].chars().next(), None | Some('-') | Some('+')))
        .min_by(|a, b| tag_order(a, b));
    if let Some(m) = prefix {
        return Some(m.tag.clone());
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?i)based on `?(v?\d+\.\d+\.\d+)").expect("fixed pattern"));
    let named = re.captures(&fork.notes)?.get(1)?.as_str().to_string();
    main.iter().find(|m| m.tag == named || m.tag == format!("v{named}") || m.tag.strip_prefix('v') == Some(named.as_str())).map(|m| m.tag.clone())
}

/// Main releases newest first, each followed by the fork releases based on it (newest first); fork releases with no known base last.
pub fn lineage(main: &[Release], forks: &[Release]) -> Vec<Row> {
    let mut main: Vec<Release> = main.to_vec();
    main.sort_by(tag_order);
    let mut forks: Vec<Release> = forks.to_vec();
    forks.sort_by(tag_order);
    let based: Vec<(Release, Option<String>)> = forks.into_iter().map(|f| { let b = base_of(&f, &main); (f, b) }).collect();
    let mut rows = vec![];
    for m in &main {
        rows.push(Row { release: m.clone(), fork: false, base: None });
        rows.extend(based.iter().filter(|(_, b)| b.as_deref() == Some(m.tag.as_str())).map(|(f, b)| Row { release: f.clone(), fork: true, base: b.clone() }));
    }
    rows.extend(based.iter().filter(|(_, b)| b.is_none()).map(|(f, _)| Row { release: f.clone(), fork: true, base: None }));
    rows
}

/// Whether the release carries the build of `asset` and its checksum.
pub fn has_build(r: &Release, asset: &str) -> bool {
    r.asset(asset).is_some() && r.asset(&format!("{asset}.sha256")).is_some()
}

/// The newest release of a repository that is not a pre-release and has a build for `asset` (this machine's).
pub fn newest<'a>(releases: &'a [Release], asset: &str) -> Option<&'a Release> {
    releases.iter().filter(|r| !r.prerelease && has_build(r, asset)).min_by(|a, b| tag_order(a, b))
}

// ---------------------------------------------------------------------------------------------------- this binary

/// Which version this binary is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// `OWNER/REPO` and tag of a release build; both none for a build from source.
    pub repo: Option<String>,
    pub tag: Option<String>,
    /// The commit a source build was made from (none when the build had no Git checkout to ask).
    pub commit: Option<String>,
}

impl Running {
    pub fn is_source(&self) -> bool {
        self.tag.is_none()
    }
}

/// The folder owner `job use` keeps source builds under, so `job use previous` can return to one.
pub const LOCAL_OWNER: &str = "_local";

/// A binary kept at `<versions>/<owner>/<repo>/<tag>/job` is that release; one at `<versions>/_local/source/<commit>/job` is a source
/// build. Else the build's own marker (`JOB_RELEASE_TAG` and `JOB_RELEASE_REPO` set by release.yml when it builds), else a source build.
pub fn identify(exe: &Path, versions_dir: &Path, marker: (Option<&str>, Option<&str>), commit: Option<&str>) -> Running {
    if let Ok(rel) = exe.strip_prefix(versions_dir) {  // fallback: a binary outside the versions folder is identified by its marker instead
        let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        if let [owner, repo, tag, "job"] = parts.as_slice() {
            if *owner == LOCAL_OWNER {
                // the folder is `<commit>-<checksum prefix>`: a commit has no `-`
                return Running { repo: None, tag: None, commit: tag.split('-').next().map(String::from) };
            }
            return Running { repo: Some(format!("{owner}/{repo}")), tag: Some(tag.to_string()), commit: None };
        }
    }
    match marker {
        (Some(tag), repo) if !tag.is_empty() => Running { repo: repo.filter(|r| !r.is_empty()).map(String::from), tag: Some(tag.to_string()), commit: None },
        _ => Running { repo: None, tag: None, commit: commit.filter(|c| !c.is_empty()).map(String::from) },
    }
}

/// [`identify`] for the running binary.
pub fn running(versions_dir: &Path) -> Result<Running> {
    // identified by where it was started from; a replaced file keeps that name
    let exe = super::exe::installed()?;
    Ok(identify(&exe, versions_dir, (option_env!("JOB_RELEASE_TAG"), option_env!("JOB_RELEASE_REPO")), option_env!("JOB_BUILD_COMMIT")))
}

/// Where downloaded releases are kept: the config key `versions_dir`, else `$XDG_DATA_HOME/job/versions`, else `~/.local/share/job/versions`.
pub fn versions_dir(set: Option<&Path>, xdg_data_home: Option<&str>, home: &Path) -> PathBuf {
    match (set, xdg_data_home.filter(|x| !x.is_empty())) {
        (Some(p), _) => p.to_path_buf(),
        (None, Some(x)) => PathBuf::from(x).join("job/versions"),
        (None, None) => home.join(".local/share/job/versions"),
    }
}

// ---------------------------------------------------------------------------------------------------- state format

fn format_path(state_dir: &Path) -> PathBuf {
    state_dir.join("format")
}

/// The number in `<state>/format` and the version that wrote it; none when the file is absent (state made before the number
/// existed is format 1).
pub fn read_format(state_dir: &Path) -> Result<Option<(u32, String)>> {
    let p = format_path(state_dir);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("read", &p, e)),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| Error::Other(format!("{}: not JSON: {e}", p.display())))?;
    let n = v["format"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| Error::Other(format!("{}: no number under \"format\"", p.display())))?;  // fallback: a number out of range is refused by the error right below
    let by = v["written_by"].as_str().ok_or_else(|| Error::Other(format!("{}: no text under \"written_by\"", p.display())))?;
    Ok(Some((n, by.to_string())))
}

/// The number the state folder has: the file's, or 1 when there is none.
pub fn state_format(state_dir: &Path) -> Result<u32> {
    Ok(read_format(state_dir)?.map_or(1, |(n, _)| n))  // fallback: a state folder with no format file is format 1 by definition
}

/// Stop with the version that can read the state folder when its format is higher than `reads`.
pub fn check_format(state_dir: &Path, reads: u32) -> Result<()> {
    match read_format(state_dir)? {
        Some((n, by)) if n > reads => Err(Error::Other(format!(
            "the state folder {} is format {n}, written by {by}; this job reads formats up to {reads}. Start {by} or a newer version (`job use {by}`)",
            state_dir.display()
        ))),
        _ => Ok(()),
    }
}

/// Record `STATE_FORMAT` and `written_by` in the state folder when the file is absent or holds a lower number.
pub fn write_format(state_dir: &Path, written_by: &str) -> Result<()> {
    if read_format(state_dir)?.is_some_and(|(n, _)| n >= STATE_FORMAT) {
        return Ok(());
    }
    let text = serde_json::json!({"format": STATE_FORMAT, "written_by": written_by}).to_string();
    write_atomic(&format_path(state_dir), text.as_bytes(), Mode::Default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(repo: &str, tag: &str, notes: &str) -> Release {
        Release { repo: repo.into(), tag: tag.into(), date: "2026-01-01".into(), line: first_line(notes), notes: notes.into(), prerelease: false, assets: vec![] }
    }

    #[test]
    fn sha256_matches_the_published_test_vectors() {
        // FIPS 180-2 appendix B and the empty message
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        // one million 'a' (several blocks)
        assert_eq!(sha256_hex(&vec![b'a'; 1_000_000]), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn checksum_files_are_read_and_bad_ones_refused() {
        let h = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(checksum_in(&format!("{h}  job-x86_64-linux\n")).unwrap(), h);
        assert!(checksum_in("not a sum").is_err());
        assert!(checksum_in("").is_err());
    }

    #[test]
    fn tags_order_as_versions() {
        let mut v: Vec<Release> = ["v0.2.0", "v0.10.0", "v0.9.1", "v0.10.0-rc.1", "v0.10.0-rc.2", "v0.1.0"].iter().map(|t| rel("o/r", t, "")).collect();
        v.sort_by(tag_order);
        assert_eq!(v.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(), ["v0.10.0", "v0.10.0-rc.2", "v0.10.0-rc.1", "v0.9.1", "v0.2.0", "v0.1.0"]);
        assert!(Semver::parse("nightly").is_none() && Semver::parse("v1.2").is_none());
    }

    #[test]
    fn the_first_line_skips_headings_and_github_credits() {
        assert_eq!(first_line("Phone alerts for finished jobs\n\nmore"), "Phone alerts for finished jobs");
        assert_eq!(first_line("## What's Changed\n* Add alerts by @bob in https://github.com/o/r/pull/3\n"), "Add alerts");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn a_fork_release_hangs_below_the_main_tag_it_is_based_on() {
        let main: Vec<Release> = ["v0.1.0", "v0.3.0", "v0.2.0", "v0.4.0"].iter().map(|t| rel("o/r", t, "")).collect();
        let forks = vec![
            rel("someone/lab", "v0.3.0-lab.1", "adds a lab-booking app"),
            rel("someone/lab", "v0.3.0-lab.2", ""),
            rel("someone/lab", "v0.30.0-x", "no prefix match: v0.3.0 is not a prefix at a boundary"),
            rel("someone/lab", "lab-1", "Based on v0.2.0"),
            rel("someone/lab", "mystery", "nothing"),
        ];
        let rows = lineage(&main, &forks);
        let got: Vec<(&str, bool, Option<&str>)> = rows.iter().map(|r| (r.release.tag.as_str(), r.fork, r.base.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("v0.4.0", false, None),
                ("v0.3.0", false, None),
                ("v0.3.0-lab.2", true, Some("v0.3.0")),
                ("v0.3.0-lab.1", true, Some("v0.3.0")),
                ("v0.2.0", false, None),
                ("lab-1", true, Some("v0.2.0")),
                ("v0.1.0", false, None),
                ("v0.30.0-x", true, None),
                ("mystery", true, None),
            ]
        );
    }

    #[test]
    fn the_highest_main_prefix_wins() {
        let main: Vec<Release> = ["v0.3.0", "v0.3.0-beta"].iter().map(|t| rel("o/r", t, "")).collect();
        assert_eq!(base_of(&rel("a/b", "v0.3.0-beta-x.1", ""), &main).as_deref(), Some("v0.3.0"));
    }

    #[test]
    fn the_api_answer_is_read_and_drafts_are_left_out() {
        let json = r#"[{"tag_name":"v0.2.0","published_at":"2026-01-02T03:04:05Z","body":"Offline copy\nmore","prerelease":false,"draft":false,"assets":[{"name":"job-x86_64-linux","browser_download_url":"http://h/a"},{"name":"x"}]},
                       {"tag_name":"v0.9.0","published_at":"2026-02-02T00:00:00Z","draft":true,"assets":[]},
                       {"tag_name":"v0.1.0","published_at":"2025-12-19T00:00:00Z","body":null,"assets":[]}]"#;
        let r = parse_releases("o/r", json).unwrap();
        assert_eq!(r.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(), ["v0.2.0", "v0.1.0"]);
        assert_eq!((r[0].date.as_str(), r[0].line.as_str(), r[0].assets.len()), ("2026-01-02", "Offline copy", 1));
        assert!(parse_releases("o/r", "{\"message\":\"rate limit\"}").unwrap_err().to_string().contains("expected a list"));
        assert!(parse_releases("o/r", "[{\"tag_name\":\"../x\",\"published_at\":\"2026-01-01\"}]").is_err());
    }

    #[test]
    fn repo_names_and_asset_names() {
        assert!(valid_repo("DanielChahine004/agent-workstation") && valid_repo("a/b.c_d"));
        for bad in ["_local/source", "a", "a/b/c", "/b", "a/", "a/..", "a b/c", "a/b;rm"] {
            assert!(!valid_repo(bad), "{bad}");
        }
        assert_eq!(asset_name("linux", "x86_64").unwrap(), "job-x86_64-linux");
        assert_eq!(asset_name("macos", "aarch64").unwrap(), "job-aarch64-darwin");
        assert!(asset_name("windows", "x86_64").is_err() && asset_name("linux", "riscv64").is_err());
    }

    #[test]
    fn a_binary_is_known_by_where_it_is_kept_then_by_its_own_marker() {
        let vd = Path::new("/d/versions");
        let r = identify(Path::new("/d/versions/o/r/v0.3.0/job"), vd, (None, None), None);
        assert_eq!((r.repo.as_deref(), r.tag.as_deref()), (Some("o/r"), Some("v0.3.0")));
        let r = identify(Path::new("/d/versions/_local/source/abc1234-1a2b3c4d/job"), vd, (None, None), None);
        assert_eq!((r.tag, r.commit.as_deref()), (None, Some("abc1234")));
        let r = identify(Path::new("/h/.local/bin/job"), vd, (Some("v0.1.0"), Some("o/r")), Some("abc"));
        assert_eq!((r.repo.as_deref(), r.tag.as_deref()), (Some("o/r"), Some("v0.1.0")));
        let r = identify(Path::new("/h/code/target/release/job"), vd, (None, None), Some("abc1234"));
        assert!(r.is_source() && r.commit.as_deref() == Some("abc1234"));
    }

    #[test]
    fn the_state_format_refuses_a_newer_folder_and_names_the_version_to_use() {
        let d = crate::core::testutil::scratch("versions_format");
        assert_eq!(state_format(&d).unwrap(), 1);
        check_format(&d, 1).unwrap();
        write_format(&d, "v0.1.0").unwrap();
        assert_eq!(read_format(&d).unwrap(), Some((1, "v0.1.0".into())));
        std::fs::write(d.join("format"), r#"{"format":2,"written_by":"v0.5.0"}"#).unwrap();
        let e = check_format(&d, 1).unwrap_err().to_string();
        assert!(e.contains("is format 2, written by v0.5.0") && e.contains("job use v0.5.0"), "{e}");
        check_format(&d, 2).unwrap();
        write_format(&d, "v0.1.0").unwrap(); // never lowers
        assert_eq!(state_format(&d).unwrap(), 2);
        std::fs::write(d.join("format"), "junk").unwrap();
        assert!(read_format(&d).is_err());
    }
}
