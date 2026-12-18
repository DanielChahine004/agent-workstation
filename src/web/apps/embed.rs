//! May a link tile's site be shown inside the dashboard (Python `embed_check`, `frame_policy`, `never_framed`; spec
//! plan/specs/apps_open_inside.md)? A check at each hop (at most 3 redirects) refuses an address that is not https or whose host
//! resolves to anything but global addresses; the request goes to the first checked address, so no second lookup can swap it. The
//! final answer's headers decide: `X-Frame-Options` refuses; every `Content-Security-Policy` `frame-ancestors` list must allow any
//! https page (`*` or `https:`) or this PC's tailnet host. A result is kept for a day.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

pub const EVERY_S: f64 = 24.0 * 3600.0;
const TIMEOUT_S: u64 = 6;
const REDIRECTS: usize = 3;

pub const NO_EMBED: &str = "apps.json sets \"embed\": false";
pub const NEVER_FRAMED: &str = "the dashboard, the voice server, a tailnet or an internal address is never framed";
const WHY_XFO: &str = "X-Frame-Options forbids framing";
const WHY_CSP: &str = "Content-Security-Policy frame-ancestors forbids framing";
const WHY_INTERNAL: &str = "the address is internal or this PC's own";
const WHY_NOT_HTTPS: &str = "the address is not https";
const WHY_REDIRECTS: &str = "more than 3 redirects";
const WHY_STATUS: &str = "the site answered with an error status";
const WHY_NO_ANSWER: &str = "the site did not answer or its certificate failed";

/// `(embed, why)`; why is one of the fixed reasons above, never text from the fetch.
pub type Verdict = (bool, &'static str);

#[derive(Default)]
pub struct Embed {
    /// url -> (verdict, when it was made)
    seen: Mutex<HashMap<String, (Verdict, f64)>>,
    /// This PC's tailnet host, as the last request through it named it.
    site: Mutex<Option<String>>,
}

impl Embed {
    pub fn note_site(&self, host: &str) {
        if host.ends_with(".ts.net") {
            *self.site.lock().expect("site lock") = Some(host.to_string());
        }
    }

    pub fn verdict(&self, url: &str) -> Option<Verdict> {
        self.seen.lock().expect("embed lock").get(url).map(|(v, _)| *v)
    }

    /// The addresses whose result is missing or a day old.
    pub fn due(&self, urls: &[String], now: f64) -> Vec<String> {
        let g = self.seen.lock().expect("embed lock");
        urls.iter().filter(|u| g.get(*u).is_none_or(|(_, t)| now - t >= EVERY_S)).cloned().collect()
    }

    pub fn put(&self, url: &str, v: Verdict, now: f64) {
        self.seen.lock().expect("embed lock").insert(url.to_string(), (v, now));
    }

    /// Check each address (up to 8 at a time) and keep the results; returns how many were checked.
    pub fn refresh(&self, urls: &[String], now: f64) -> usize {
        let due = self.due(urls, now);
        let site = self.site.lock().expect("site lock").clone();
        for chunk in due.chunks(8) {
            let results: Vec<(String, Verdict)> = std::thread::scope(|s| {
                let hs: Vec<_> = chunk.iter().map(|u| s.spawn(|| (u.clone(), check(u, site.as_deref())))).collect();
                hs.into_iter().map(|h| h.join().expect("the embed check does not panic")).collect()
            });
            for (u, v) in results {
                self.put(&u, v, now);
            }
        }
        due.len()
    }

    /// True for an address the viewer must never frame (Python `never_framed`).
    pub fn never_framed(&self, url: &str) -> bool {
        let site = self.site.lock().expect("site lock").clone();
        never_framed(url, site.as_deref())
    }
}

/// `(host, port, path-and-query)` of an `https://` address.
pub fn split_https(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len()); // fallback: an address with no path ends at its host
    let (auth, tail) = rest.split_at(end);
    let auth = auth.rsplit('@').next().expect("rsplit yields a piece");
    let (host, port) = match auth.rsplit_once(':').filter(|(h, p)| !h.ends_with(']') || p.chars().all(|c| c.is_ascii_digit())) {
        // fallback: an address whose port is not a number cannot be checked, so it has no address
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h, p.parse::<u16>().ok()?),
        _ => (auth, 443),
    };
    let host = host.trim_matches(['[', ']']).to_lowercase().trim_end_matches('.').to_string();
    if host.is_empty() {
        return None;
    }
    let tail = tail.split('#').next().expect("split yields a piece");
    let path = if tail.is_empty() { "/".to_string() } else if tail.starts_with('?') { format!("/{tail}") } else { tail.to_string() };
    Some((host, port, path))
}

/// Is this IP address global (not loopback, private, link-local, shared 100.64.0.0/10, documentation, multicast, unspecified,
/// IPv6 local)?
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => global4(a),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => global4(v4),
            None => global6(a),
        },
    }
}

fn global4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_unspecified() || a.is_loopback() || a.is_private() || a.is_link_local() || a.is_broadcast() || a.is_multicast() || a.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || o[0] >= 240)
}

fn global6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    !(a.is_unspecified() || a.is_loopback() || a.is_multicast() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 || (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] == 0x2001 && s[1] < 0x200) || s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
}

fn own_host_names(site: Option<&str>) -> Vec<String> {
    let mut v = vec!["localhost".to_string()];
    if let Some(s) = site {
        v.push(s.to_lowercase());
    }
    // fallback: a machine with no readable host name has no own name to match
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        v.push(h.trim().to_lowercase());
    }
    v
}

fn internal_host(host: &str, site: Option<&str>) -> bool {
    host.is_empty() || host == "localhost" || host.ends_with(".localhost") || host.ends_with(".ts.net") || own_host_names(site).iter().any(|n| n == host)
}

/// Python `never_framed`: this PC's names, any `*.ts.net` host, localhost, and an IP literal that is not global.
pub fn never_framed(url: &str, site: Option<&str>) -> bool {
    let host = match url.split_once("://") {
        Some((_, rest)) => {
            let auth = rest.split(['/', '?', '#']).next().expect("split yields a piece").rsplit('@').next().expect("rsplit yields a piece");
            // fallback: an authority with no port is the host itself
            let h = if auth.starts_with('[') { auth.split(']').next().expect("split yields a piece").trim_start_matches('[') } else { auth.rsplit_once(':').map_or(auth, |(h, _)| h) };
            h.to_lowercase().trim_end_matches('.').to_string()
        }
        // fallback: an address with no scheme has no host and counts as internal
        None => String::new(),
    };
    if internal_host(&host, site) {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => !is_global(ip),
        Err(_) => false, // fallback: a name that is not an IP literal is judged by its lookup at check time
    }
}

/// Why an address cannot be checked: it is internal, or it does not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    Internal,
    NoAnswer,
}

/// The addresses `host` resolves to when every one is global and the host is none of this PC's names.
fn public_ips(host: &str, port: u16, site: Option<&str>) -> Result<Vec<IpAddr>, Unusable> {
    if internal_host(host, site) {
        return Err(Unusable::Internal);
    }
    // fallback: a name that does not resolve is the fixed reason "did not answer"
    let Ok(addrs) = (host, port).to_socket_addrs() else { return Err(Unusable::NoAnswer) };
    let mut ips: Vec<IpAddr> = vec![];
    for a in addrs {
        if !ips.contains(&a.ip()) {
            ips.push(a.ip());
        }
    }
    if ips.is_empty() {
        return Err(Unusable::NoAnswer);
    }
    if ips.iter().any(|ip| !is_global(*ip)) {
        return Err(Unusable::Internal);
    }
    Ok(ips)
}

/// Python `frame_policy`: `(embed, why)` from the final answer's headers.
pub fn frame_policy(headers: &[(String, String)], site: Option<&str>) -> Verdict {
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-frame-options") && !v.trim().is_empty()) {
        return (false, WHY_XFO);
    }
    let domain = site.and_then(|s| s.split_once('.').map(|(_, d)| d.to_string()));
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("content-security-policy") {
            continue;
        }
        for d in v.split(';') {
            let parts: Vec<&str> = d.split_whitespace().collect();
            if parts.first().is_none_or(|p| !p.eq_ignore_ascii_case("frame-ancestors")) {
                continue;
            }
            let ok = parts[1..].iter().map(|s| s.to_lowercase()).any(|s| {
                if s == "*" || s == "https:" {
                    return true;
                }
                let h = s.trim_end_matches('/').rsplit("://").next().expect("rsplit yields a piece").split(':').next().expect("split yields a piece").to_string();
                site.is_some_and(|o| h == o.to_lowercase()) || h == "*.ts.net" || domain.as_ref().is_some_and(|d| h == format!("*.{}", d.to_lowercase()))
            });
            if !ok {
                return (false, WHY_CSP);
            }
        }
    }
    (true, "")
}

/// The address a `Location` header names, from the address that answered with it.
pub fn join(base: &str, loc: &str) -> String {
    if loc.contains("://") {
        return loc.to_string();
    }
    let (host, port, path) = split_https(base).expect("the base is an https address that was just fetched");
    let origin = if port == 443 { format!("https://{host}") } else { format!("https://{host}:{port}") };
    if let Some(rest) = loc.strip_prefix("//") {
        format!("https://{rest}")
    } else if loc.starts_with('/') {
        format!("{origin}{loc}")
    } else {
        // fallback: a path with no slash has no directory part
        let dir = path.split(['?', '#']).next().expect("split yields a piece").rsplit_once('/').map_or("", |(d, _)| d);
        format!("{origin}{dir}/{loc}")
    }
}

/// What a fetch of one address answered.
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// One GET over https to the checked `ip` (the certificate is checked for the address's own host name), no cookies, no redirects.
fn pinned_fetch(url: &str, ip: IpAddr, port: u16) -> Result<Answer, String> {
    let resolver = move |_: &str| -> std::io::Result<Vec<SocketAddr>> { Ok(vec![SocketAddr::new(ip, port)]) };
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(TIMEOUT_S)).resolver(resolver).user_agent("workstation-dashboard embed check").build();
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(e.to_string()),
    };
    let mut headers = vec![];
    for n in resp.headers_names() {
        for v in resp.all(&n) {
            headers.push((n.clone(), v.to_string()));
        }
    }
    Ok(Answer { status: resp.status(), headers })
}

/// Python `embed_check`, with the fetch replaceable for tests.
type Fetch<'a> = &'a dyn Fn(&str, IpAddr, u16) -> Result<Answer, String>;
type Resolve<'a> = &'a dyn Fn(&str, u16) -> Result<Vec<IpAddr>, Unusable>;

pub fn check_with(url: &str, site: Option<&str>, fetch: Fetch, resolve: Resolve) -> Verdict {
    let mut url = url.to_string();
    for _ in 0..=REDIRECTS {
        // fallback: an address that is not https is the fixed reason "not https"
        let Some((host, port, _)) = split_https(&url) else { return (false, WHY_NOT_HTTPS) };
        let ips = match resolve(&host, port) {
            Ok(v) => v,
            Err(Unusable::Internal) => return (false, WHY_INTERNAL),
            Err(Unusable::NoAnswer) => return (false, WHY_NO_ANSWER),
        };
        // fallback: a fetch that fails is the fixed reason "did not answer", not a guess about framing
        let Ok(ans) = fetch(&url, ips[0], port) else { return (false, WHY_NO_ANSWER) };
        if matches!(ans.status, 301 | 302 | 303 | 307 | 308) {
            let Some((_, loc)) = ans.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("location")) else { return (false, WHY_STATUS) };
            url = join(&url, loc);
            continue;
        }
        if ans.status >= 400 {
            return (false, WHY_STATUS);
        }
        return frame_policy(&ans.headers, site);
    }
    (false, WHY_REDIRECTS)
}

pub fn check(url: &str, site: Option<&str>) -> Verdict {
    check_with(url, site, &pinned_fetch, &|h, p| public_ips(h, p, site))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(k: &str, v: &str) -> (String, String) {
        (k.into(), v.into())
    }

    #[test]
    fn frame_rules_as_python() {
        assert_eq!(frame_policy(&[], None), (true, ""));
        assert_eq!(frame_policy(&[h("X-Frame-Options", "SAMEORIGIN")], None), (false, WHY_XFO));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors 'none'")], None), (false, WHY_CSP));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "default-src 'self'")], None), (true, ""));
        assert_eq!(frame_policy(&[h("content-security-policy", "frame-ancestors *")], None), (true, ""));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors https:")], None), (true, ""));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors https://pc.tail1.ts.net")], Some("pc.tail1.ts.net")), (true, ""));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors https://*.tail1.ts.net")], Some("pc.tail1.ts.net")), (true, ""));
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors https://other.example")], Some("pc.tail1.ts.net")), (false, WHY_CSP));
        // every policy must allow: a second one that forbids wins
        assert_eq!(frame_policy(&[h("Content-Security-Policy", "frame-ancestors *"), h("Content-Security-Policy", "frame-ancestors 'self'")], None), (false, WHY_CSP));
    }

    #[test]
    fn global_addresses() {
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700::1111", "140.82.112.3"] {
            assert!(is_global(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.1", "172.16.0.1", "169.254.1.1", "100.64.0.1", "100.127.255.1", "0.0.0.0", "224.0.0.1", "::1", "fe80::1", "fc00::1", "::ffff:10.0.0.1", "2001:db8::1", "198.18.0.1", "255.255.255.255"] {
            assert!(!is_global(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn never_framed_as_python() {
        for u in ["https://localhost/x", "https://pc.tail1.ts.net:8765/", "https://127.0.0.1/", "https://10.0.0.5/", "https://[::1]/", "https://a.localhost/", "https://100.100.1.1/"] {
            assert!(never_framed(u, None), "{u}");
        }
        assert!(never_framed("https://mybox.example/", Some("mybox.example")));
        for u in ["https://example.com/", "https://danielchahine004.github.io/paperstore/?study=a/b", "https://8.8.8.8/"] {
            assert!(!never_framed(u, None), "{u}");
        }
    }

    #[test]
    fn address_split_and_join() {
        assert_eq!(split_https("https://Example.com/a?b=1#f"), Some(("example.com".into(), 443, "/a?b=1".into())));
        assert_eq!(split_https("https://example.com:8443"), Some(("example.com".into(), 8443, "/".into())));
        assert_eq!(split_https("https://example.com?x=1"), Some(("example.com".into(), 443, "/?x=1".into())));
        assert_eq!(split_https("http://example.com/"), None);
        assert_eq!(join("https://a.com/x/y", "/z"), "https://a.com/z");
        assert_eq!(join("https://a.com/x/y", "z"), "https://a.com/x/z");
        assert_eq!(join("https://a.com/x/y", "//b.com/q"), "https://b.com/q");
        assert_eq!(join("https://a.com/x", "https://c.com/"), "https://c.com/");
    }

    fn run_check(answers: Vec<Answer>, resolve: Result<Vec<IpAddr>, Unusable>) -> Verdict {
        let i = std::cell::Cell::new(0);
        let answers = std::cell::RefCell::new(answers);
        check_with(
            "https://a.example/",
            None,
            &|_, _, _| {
                i.set(i.get() + 1);
                Ok(answers.borrow_mut().remove(0))
            },
            &|_, _| resolve.clone(),
        )
    }

    fn ans(status: u16, hs: &[(&str, &str)]) -> Answer {
        Answer { status, headers: hs.iter().map(|(a, b)| h(a, b)).collect() }
    }

    #[test]
    fn the_check_follows_redirects_and_judges_the_last_answer() {
        let ip = vec!["8.8.8.8".parse().unwrap()];
        assert_eq!(run_check(vec![ans(200, &[])], Ok(ip.clone())), (true, ""));
        assert_eq!(run_check(vec![ans(302, &[("Location", "/b")]), ans(200, &[("X-Frame-Options", "DENY")])], Ok(ip.clone())), (false, WHY_XFO));
        assert_eq!(run_check(vec![ans(404, &[])], Ok(ip.clone())), (false, WHY_STATUS));
        assert_eq!(run_check(vec![ans(301, &[])], Ok(ip.clone())), (false, WHY_STATUS));
        assert_eq!(run_check((0..4).map(|_| ans(302, &[("Location", "/b")])).collect(), Ok(ip.clone())), (false, WHY_REDIRECTS));
        assert_eq!(run_check(vec![], Err(Unusable::Internal)), (false, WHY_INTERNAL));
        assert_eq!(run_check(vec![], Err(Unusable::NoAnswer)), (false, WHY_NO_ANSWER));
    }
}
