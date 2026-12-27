//! Chrome policies that would block the VPN client's link or start it without Chrome's own say, judged from what the registry holds.
//! Only a warning in `vpn status` now: Chrome itself decides the launch, so the helper does not refuse a run over a policy.
//!
//! Chrome on Windows reads a policy from `Software\Policies\Google\Chrome` or `Software\Policies\Chromium` (HKLM or HKCU), and a
//! recommended one from the `Recommended` key below it. A list policy is either a subkey of numbered values (`URLAllowlist\1`) or one
//! value of JSON; a list-of-dictionaries policy (`AutoLaunchProtocolsFromOrigins`) is one value of JSON, and a numbered subkey of JSON
//! dictionaries is read too. Nothing here reads the registry: `winvpn.rs` does, and hands over every value's text.

use crate::json::{self, Json};

/// The policies that can block a link, or start a program for it without Chrome's own dialog.
pub const POLICIES: [&str; 3] = ["AutoLaunchProtocolsFromOrigins", "URLAllowlist", "URLBlocklist"];

/// What the policies do to the client's link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Judged {
    /// A policy lets pages start the client with no dialog (AutoLaunchProtocolsFromOrigins, or a URLAllowlist entry).
    pub auto_allow: bool,
    /// URLBlocklist has an entry for the scheme, a configured host or everything.
    pub block: bool,
}

impl Judged {
    /// The text `vpn status` shows, if any policy matters. Fixed words: never a pattern or value of the registry.
    pub fn warning(self) -> Option<&'static str> {
        match (self.auto_allow, self.block) {
            (false, false) => None,
            (true, false) => Some("a Chrome policy lets pages open the VPN client without asking"),
            (false, true) => Some("a Chrome policy may block the VPN client's link or the VPN page"),
            (true, true) => Some("Chrome policies both block and auto-allow the VPN client's link; the outcome is Chrome's"),
        }
    }
}

/// Where a value was held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Form {
    /// The whole policy in one value (JSON).
    One,
    /// One numbered value of the policy's subkey.
    Numbered,
}

/// One value of one policy, as text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// For example `HKLM Chromium Recommended`: never a value.
    pub place: String,
    pub policy: String,
    pub form: Form,
    pub text: String,
}

fn unreadable(e: &Entry) -> String {
    format!("the Chrome policy {} ({}) cannot be read, so the run was not started", e.policy, e.place)
}

/// The host of an address or URL-filter pattern: after `://`, up to `/ : ? #`, lower case, no leading `.` or `*.`.
fn host_of(p: &str) -> String {
    let rest = p.split_once("://").map_or(p, |(_, r)| r); // fallback: a pattern with no scheme is all host and path
    let h = rest.split(['/', ':', '?', '#']).next().unwrap_or_default(); // fallback: split always gives a first part
    h.trim_start_matches("*.").trim_start_matches('.').to_ascii_lowercase()
}

/// Whether a URLAllowlist or URLBlocklist pattern covers a listed scheme or a configured host.
fn pattern_matches(pattern: &str, schemes: &[&str], hosts: &[String]) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    if p == "*" {
        return true;
    }
    if schemes.iter().any(|s| p.starts_with(&format!("{s}:"))) {
        return true;
    }
    let h = host_of(&p);
    if h == "*" {
        return true;
    }
    !h.is_empty() && hosts.iter().any(|c| *c == h || c.ends_with(&format!(".{h}")))
}

/// What the values do: `auto_allow` when AutoLaunchProtocolsFromOrigins names a listed scheme or URLAllowlist holds a pattern for a
/// listed scheme or a configured host (`hosts`, lower case); `block` when URLBlocklist does. A value that cannot be read is an error,
/// never a pass.
pub fn judge(entries: &[Entry], schemes: &[&str], hosts: &[String]) -> Result<Judged, String> {
    let mut hit = Judged::default();
    for e in entries {
        match e.policy.as_str() {
            "AutoLaunchProtocolsFromOrigins" => {
                let j = json::parse(&e.text).map_err(|_| unreadable(e))?;
                let dicts: Vec<&Json> = match (&j, &e.form) {
                    (Json::Arr(a), _) => a.iter().collect(),
                    (Json::Obj(_), Form::Numbered) => vec![&j],
                    _ => return Err(unreadable(e)),
                };
                for d in dicts {
                    let proto = d.get("protocol").and_then(Json::as_str).ok_or_else(|| unreadable(e))?;
                    if schemes.iter().any(|s| s.eq_ignore_ascii_case(proto.trim_end_matches(':'))) {
                        hit.auto_allow = true;
                    }
                }
            }
            "URLAllowlist" | "URLBlocklist" => {
                let patterns: Vec<String> = match e.form {
                    Form::Numbered => vec![e.text.clone()],
                    Form::One => match json::parse(&e.text).map_err(|_| unreadable(e))? {
                        Json::Arr(a) => a.iter().map(|x| x.as_str().map(str::to_string).ok_or_else(|| unreadable(e))).collect::<Result<_, _>>()?,
                        _ => return Err(unreadable(e)),
                    },
                };
                if patterns.iter().any(|p| pattern_matches(p, schemes, hosts)) {
                    if e.policy == "URLBlocklist" {
                        hit.block = true;
                    } else {
                        hit.auto_allow = true;
                    }
                }
            }
            _ => return Err(unreadable(e)),
        }
    }
    Ok(hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(policy: &str, form: Form, text: &str) -> Entry {
        Entry { place: "HKCU Chrome".into(), policy: policy.into(), form, text: text.into() }
    }
    const S: [&str; 2] = ["f5-vpn", "f5-epi"];

    fn hosts() -> Vec<String> {
        vec!["vpn.test".into(), "signin.test".into()]
    }

    /// Chrome's policy documentation: AutoLaunchProtocolsFromOrigins is a list of {"allowed_origins": [...], "protocol": "..."}.
    #[test]
    fn auto_launch_json_naming_any_listed_scheme_is_a_hit_in_both_forms() {
        let one = r#"[{"allowed_origins":["*"],"protocol":"zoommtg"},{"allowed_origins":["https://a.test"],"protocol":"F5-EPI"}]"#;
        assert!(judge(&[e("AutoLaunchProtocolsFromOrigins", Form::One, one)], &S, &hosts()).unwrap().auto_allow);
        let one_clean = r#"[{"allowed_origins":["*"],"protocol":"zoommtg"}]"#;
        assert_eq!(judge(&[e("AutoLaunchProtocolsFromOrigins", Form::One, one_clean)], &S, &hosts()).unwrap(), Judged::default());
        let numbered = r#"{"allowed_origins":["*"],"protocol":"f5-vpn"}"#;
        assert!(judge(&[e("AutoLaunchProtocolsFromOrigins", Form::Numbered, numbered)], &S, &hosts()).unwrap().auto_allow);
    }

    #[test]
    fn url_allowlist_patterns_for_a_scheme_or_a_configured_host_are_a_hit() {
        let hit = |pat: &str| judge(&[e("URLAllowlist", Form::Numbered, pat)], &S, &hosts()).unwrap().auto_allow;
        assert!(hit("f5-vpn://*"));
        assert!(hit("f5-epi:"));
        assert!(hit("vpn.test"), "a host-only entry counts");
        assert!(hit("https://vpn.test/path"));
        assert!(hit(".signin.test"));
        assert!(hit("test"), "a parent domain covers the host");
        assert!(hit("*"));
        assert!(hit("https://*"));
        assert!(!hit("example.org"));
        assert!(!hit("notvpn.test"), "a host that only ends with the same letters is another host");
        assert!(!hit("other-scheme://x"));
        let one = r#"["example.org","vpn.test"]"#;
        assert!(judge(&[e("URLAllowlist", Form::One, one)], &S, &hosts()).unwrap().auto_allow);
        assert!(!judge(&[e("URLAllowlist", Form::One, r#"["example.org"]"#)], &S, &hosts()).unwrap().auto_allow);
    }

    #[test]
    fn a_value_that_cannot_be_read_is_an_error_never_a_pass() {
        for (p, f, t) in [
            ("AutoLaunchProtocolsFromOrigins", Form::One, "{not json"),
            ("AutoLaunchProtocolsFromOrigins", Form::One, r#"{"protocol":"x"}"#),
            ("AutoLaunchProtocolsFromOrigins", Form::One, r#"[{"allowed_origins":[]}]"#),
            ("AutoLaunchProtocolsFromOrigins", Form::One, "7"),
            ("URLAllowlist", Form::One, "vpn.test"),
            ("URLAllowlist", Form::One, "[1]"),
            ("URLAllowlist", Form::One, r#"{"a":1}"#),
        ] {
            assert!(judge(&[e(p, f, t)], &S, &hosts()).is_err(), "{p} {t}");
        }
        let err = judge(&[e("URLAllowlist", Form::One, "x")], &S, &hosts()).unwrap_err();
        assert!(err.contains("URLAllowlist") && err.contains("HKCU Chrome") && !err.contains(" x"), "{err}");
    }

    #[test]
    fn nothing_held_is_no_hit() {
        assert_eq!(judge(&[], &S, &hosts()).unwrap(), Judged::default());
        assert_eq!(Judged::default().warning(), None);
    }

    /// A blocklist entry for the scheme, a configured host or everything blocks; an allowlist one auto-allows: each its own warning.
    #[test]
    fn a_blocklist_entry_is_a_block_and_the_warnings_differ() {
        let b = |pat: &str| judge(&[e("URLBlocklist", Form::Numbered, pat)], &S, &hosts()).unwrap();
        assert!(b("f5-vpn://*").block && !b("f5-vpn://*").auto_allow);
        assert!(b("*").block);
        assert!(b("vpn.test").block);
        assert!(!b("example.org").block);
        assert!(judge(&[e("URLBlocklist", Form::One, r#"["f5-epi:"]"#)], &S, &hosts()).unwrap().block);
        assert!(judge(&[e("URLBlocklist", Form::One, "x")], &S, &hosts()).is_err(), "unreadable is an error, never a pass");
        let both = Judged { auto_allow: true, block: true };
        let w = [Judged { auto_allow: true, block: false }.warning(), Judged { auto_allow: false, block: true }.warning(), both.warning()];
        assert!(w.iter().all(Option::is_some));
        assert!(w[0] != w[1] && w[1] != w[2] && w[0] != w[2]);
    }
}
