//! Chrome DevTools over a pipe (`--remote-debugging-pipe`): JSON messages, each ended by a NUL byte, written to Chrome's fd 3 and read from
//! its fd 4. This module knows nothing of Windows: it works on any `Read` and `Write`, so a fake Chrome tests it on Linux. `CdpBrowser`
//! is the `vpn::Browser` the worker drives. It reads no field's value and types into nothing: it looks for a visible password field,
//! looks for a visible button by its text, clicks it, and watches the navigations Chrome is asked for.
//!
//! The page is hostile (spec_vpn_fix1.md, spec_vpn_fix2.md). So: every script runs in an isolated world (the page's overrides of built-ins
//! cannot reach it); the main frame's origin is read from Chrome (`Page.getFrameTree`), not from the page, and checked again inside each
//! press; every error text here is fixed or made of Chrome's own codes, never a page's exception, value, title or URL; Chrome's events
//! are filtered before they are parsed, so a page that floods them cannot grow this program's memory.
//!
//! Lesson of the second review: judge each origin and each link over the order of events, not at one moment. A page can change in the
//! time between two polls (it goes to another origin, asks for the link there, and comes back within 20 ms). So `Watch` reads Chrome's
//! events in the order Chrome sent them, as they arrive, and stamps each link with the main-frame document committed before it in that
//! stream (`Page.frameNavigated`); a poll's later look at the origin is never used to judge a link.

use crate::json::{self, Json};
use crate::shape::{Arrival, Caught};
use crate::vpn::{Browser, PageLook, Press};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long one DevTools call may take (never longer than what is left of the run).
const CALL_WAIT: Duration = Duration::from_secs(10);
/// What each call of the start waits for (a Chrome starting on a loaded PC can take longer than a call of a running one).
const START_CALL_WAIT: Duration = Duration::from_secs(45);
/// How long Chrome has, after `Browser.close`, to answer and end before the helper ends the process it started.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// What `close` gets at least, when the run's time is already used up.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// How long Chrome has to show its first page after it starts.
const TARGET_WAIT: Duration = Duration::from_secs(15);
/// The largest message read from Chrome; a larger one ends the run.
const MAX_MESSAGE: usize = 16 << 20;
/// An event larger than this is dropped unparsed (a link is at most 2049 bytes; the rest is headers and the page's own data).
const MAX_EVENT: usize = 256 << 10;
/// Messages waiting between the reader thread and the run: a page that floods Chrome's events waits here, not in memory.
const CHANNEL_DEPTH: usize = 256;
/// Links (and pop-ups) kept at most, the oldest going first.
const MAX_LINKS: usize = 64;
/// How many of the helper's own navigation loader ids are kept.
const MAX_OWN_LOADERS: usize = 16;
/// A link longer than this is stored cut at this length, which the link check then refuses.
const MAX_LINK: usize = 2049;
/// What a Chrome error that means "the page changed under the call" ends with (a fixed text; the page's own message is never kept).
const LOST: &str = " (the page changed under the call)";

/// Whether an error from a call means the page navigated between creating the script's world and running the script in it.
pub fn is_lost(e: &str) -> bool {
    e.ends_with(LOST)
}

/// The Chrome process the worker started: ended by its own handle, never by a name.
pub trait ChromeProc: Send {
    /// Whether the process still runs.
    fn alive(&mut self) -> Result<bool, String>;
    /// Ends the process this helper started (its handle, so no other process can be hit).
    fn terminate(&mut self) -> Result<(), String>;
    fn pid(&self) -> u32;
}

/// Whether the message's first bytes name this method (Chrome writes `"method"` first).
fn has_method(msg: &[u8], m: &str) -> bool {
    let p = format!("\"method\":\"{m}\"");
    msg[..msg.len().min(128)].windows(p.len()).any(|w| w == p.as_bytes())
}

/// Schemes that Chrome handles itself (no "Open ...?" dialog): the web, the document kinds, and Chrome's own. Any other scheme is
/// external: Chrome asks to start a program for it, and the helper takes the page away from the dialog (spec fix 6, 6a.2).
const INTERNAL_SCHEMES: [&str; 17] = ["http", "https", "about", "blob", "data", "file", "javascript", "chrome", "chrome-error", "chrome-extension", "chrome-untrusted", "chrome-search", "devtools", "view-source", "filesystem", "ws", "wss"];

/// The scheme of an address (lower case), if it has one.
fn scheme_of(url: &str) -> Option<String> {
    let (s, _) = url.split_once(':')?;
    let ok = !s.is_empty() && s.len() <= 32 && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    ok.then(|| s.to_ascii_lowercase())
}

/// Whether an address is for a program, not for Chrome (a scheme that is not in `INTERNAL_SCHEMES`).
pub fn is_external(url: &str) -> bool {
    scheme_of(url).is_some_and(|s| !INTERNAL_SCHEMES.contains(&s.as_str()))
}

/// Whether the message (searched as bytes, before it is parsed) has a `"url":"..."` of an external scheme.
fn names_external(msg: &[u8]) -> bool {
    const KEY: &[u8] = b"\"url\":\"";
    let mut i = 0;
    while let Some(at) = msg[i..].windows(KEY.len()).position(|w| w == KEY) {
        let start = i + at + KEY.len();
        let head: Vec<u8> = msg[start..].iter().copied().take_while(|b| *b != b'"').take(40).collect();
        if is_external(&String::from_utf8_lossy(&head)) {
            return true;
        }
        i = start;
    }
    false
}

/// The events worth keeping, decided from the message's first bytes before it is parsed: where the main frame went, a failed load (for
/// certificate errors), and, only when the message names the link's scheme, a requested navigation, a request, or a new window.
fn wanted_event(msg: &[u8], prefixes: &[String]) -> bool {
    if has_method(msg, "Page.frameNavigated") || has_method(msg, "Network.loadingFailed") {
        return true;
    }
    // every new window or tab, and every frame that goes, is wanted: they are how a second target and a foreign frame are seen
    if has_method(msg, "Target.targetCreated") || has_method(msg, "Target.targetDestroyed") || has_method(msg, "Page.frameDetached") {
        return true;
    }
    // a frame target that attaches (its session gets the domains turned on), and a download that was refused (counted)
    if has_method(msg, "Target.attachedToTarget") || has_method(msg, "Browser.downloadWillBegin") {
        return true;
    }
    let has = |needle: &str| msg.windows(needle.len()).any(|w| w == needle.as_bytes());
    // a main-frame document request is wanted whatever its address: its redirect chain must be seen
    if has_method(msg, "Network.requestWillBeSent") && has("\"type\":\"Document\"") {
        return true;
    }
    let linkish = ["Page.frameRequestedNavigation", "Network.requestWillBeSent", "Target.targetInfoChanged"].iter().any(|m| has_method(msg, m));
    linkish && (prefixes.iter().any(|p| has(p)) || names_external(msg))
}

/// A navigation to the hand-off scheme that Chrome was asked for, with the main-frame document that was committed when it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    /// The origin of the main frame's committed document at that point of the event stream.
    pub origin: String,
    /// Asked for by the main frame (not a child frame, and for a pop-up: opened by the main frame).
    pub main: bool,
    /// How it reached Chrome: a navigation, a redirect of the main frame's request, or a new window.
    pub via: Arrival,
    /// The redirect chain that led to it stayed on the portal (true for a link that was not a redirect).
    pub chain_ok: bool,
    /// A frame from another origin than the portal's was in the page when it came.
    pub foreign: bool,
}

/// The fixed texts of the faults the event stream shows (spec_vpn_fix3.md, rule 1). None holds anything of a page.
pub const FAULT_TARGET: &str = "a second window or tab was opened";
pub const FAULT_COMMIT: &str = "the VPN page moved to a page that is not on the VPN site or a sign-in site";
pub const FAULT_FRAMES: &str = "too many frames from another site on the VPN page";
pub const FAULT_MULTI: &str = "more than one link to the VPN client was asked for";
pub const FAULT_CHAIN: &str = "the link came through a redirect that left the VPN site";
pub const FAULT_FOREIGN: &str = "a frame from another site was on the VPN page when the link came";
/// Said when an event the rules depend on was too large to read (a redirect chain not seen whole is not clean).
pub const EVENT_TOO_BIG: &str = "Chrome sent an event too large to check (over 256 KB); the run was stopped";

/// Said when an event the rules depend on could not be read at all.
pub const EVENT_UNREADABLE: &str = "Chrome sent an event that could not be read; the run was stopped";

/// The kinds of event the rules read. One too large to read: it fails the run only if it can carry a main-frame navigation, a document
/// redirect or a window opened with the link (`big_event_fails`); another is dropped and counted. One that cannot be parsed fails the run.
const RULE_EVENTS: [&str; 6] = ["Network.requestWillBeSent", "Page.frameRequestedNavigation", "Page.frameDetached", "Target.targetCreated", "Target.targetDestroyed", "Target.targetInfoChanged"];

/// Whether an event too large to read (a rule kind) fails the run. The bytes are searched, not parsed: a navigation request, a window
/// or a frame target can carry a link; a document request can carry a redirect chain; any other (a 300 KB POST of a script's, a frame
/// or target going away) cannot, and is dropped by the caller and counted.
fn big_event_fails(msg: &[u8], prefixes: &[String]) -> bool {
    let has = |needle: &str| msg.windows(needle.len()).any(|w| w == needle.as_bytes());
    if ["Page.frameRequestedNavigation", "Target.targetCreated", "Target.targetInfoChanged"].iter().any(|m| has_method(msg, m)) {
        return true;
    }
    has_method(msg, "Network.requestWillBeSent") && (has("\"type\":\"Document\"") || prefixes.iter().any(|p| has(p)))
}

/// What a run saw, as counts only (never an address or a name): written to the record and, for `vpn inspect`, to the shape file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Distinct links of a listed scheme asked for before button 1.
    pub links_before_button_1: u32,
    /// Distinct links of a listed scheme asked for from a frame that is not the main one.
    pub links_from_frames: u32,
    /// Distinct external schemes seen that are not a listed one.
    pub other_schemes: u32,
    /// Downloads a page began (all refused).
    pub downloads: u32,
    /// Frames from another site than the portal's, on the portal page and on the sign-in pages.
    pub cross_site_frames_portal: u32,
    pub cross_site_frames_signin: u32,
}

/// Whose host a cookie belongs to, to the report: only these two names are ever written, never a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieHost {
    Portal,
    SignIn,
    Other,
}

impl CookieHost {
    pub fn name(self) -> &'static str {
        match self {
            CookieHost::Portal => "portal host",
            CookieHost::SignIn => "sign-in host",
            CookieHost::Other => "other host",
        }
    }
}

/// The cookies of the browser as counts: how many last for the session only, and for each dated one the whole days it has left. No
/// name, value or domain is kept (spec_vpn_fix6.md, Away 1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CookieReport {
    pub session: u32,
    /// (whole days to expiry, rounded down; a cookie already out of date is -1; whose host), at most `MAX_COOKIES_LISTED`.
    pub dated: Vec<(i64, CookieHost)>,
    /// How many dated cookies there were in all (past the list's cap).
    pub dated_total: u32,
}

const MAX_COOKIES_LISTED: usize = 64;

/// The host of an origin (`scheme://host[:port]`), lower case.
fn host_of_origin(o: &str) -> String {
    let rest = o.split_once("://").map_or(o, |x| x.1); // fallback: an origin without a scheme is read as it is
    rest.split(['/', ':']).next().unwrap_or_default().to_ascii_lowercase() // fallback: split always gives a first part
}

/// Reads the answer of `Network.getAllCookies` into counts. A cookie is dated when it is not a session cookie; `now` is Unix seconds.
pub fn cookie_report(answer: &Json, now: i64, portal: &str, signin: &[String]) -> CookieReport {
    let hosts = |h: &str, o: &str| {
        let h = h.trim_start_matches('.').to_ascii_lowercase();
        let o = o.to_string();
        !h.is_empty() && !o.is_empty() && (h == o || h.ends_with(&format!(".{o}")) || o.ends_with(&format!(".{h}")))
    };
    let (ph, sh): (String, Vec<String>) = (host_of_origin(portal), signin.iter().map(|s| host_of_origin(s)).collect());
    let mut r = CookieReport::default();
    let Some(Json::Arr(cs)) = answer.get("cookies") else { return r };
    for c in cs {
        let session = c.get("session").and_then(Json::as_bool).unwrap_or(false); // fallback: a cookie that does not say it is a session one is counted as dated
        if session {
            r.session = r.session.saturating_add(1);
            continue;
        }
        let exp = c.get("expires").and_then(Json::as_f64).unwrap_or(0.0); // fallback: no expiry given reads as already out of date
        let days = if exp > 0.0 { ((exp - now as f64) / 86400.0).floor() as i64 } else { -1 };
        let dom = c.get("domain").and_then(Json::as_str).unwrap_or_default(); // fallback: no domain is an unknown host
        let host = if hosts(dom, &ph) {
            CookieHost::Portal
        } else if sh.iter().any(|s| hosts(dom, s)) {
            CookieHost::SignIn
        } else {
            CookieHost::Other
        };
        r.dated_total = r.dated_total.saturating_add(1);
        if r.dated.len() < MAX_COOKIES_LISTED {
            r.dated.push((days, host));
        }
    }
    r
}

/// What a frame's origin is, to the run: shapes only, never a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// The portal's own origin.
    Same,
    /// One of the named sign-in origins.
    SignIn,
    /// Any other.
    Other,
}

impl FrameKind {
    pub fn name(self) -> &'static str {
        match self {
            FrameKind::Same => "same-origin",
            FrameKind::SignIn => "signin",
            FrameKind::Other => "<other>",
        }
    }
}

/// The origin of an address (`scheme://host[:port]`, lower case, no port that is the scheme's own), as Chrome writes a security origin.
pub fn origin_of(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return String::new() }; // fallback: an address with no scheme has no origin, which matches no allowed one
    let auth = rest.split(['/', '?', '#']).next().unwrap_or(""); // fallback: split always gives a first part
    let host = auth.rsplit_once('@').map_or(auth, |p| p.1); // fallback: no user part means the whole authority is the host
    let host = host.to_ascii_lowercase();
    let host = match (scheme, host.strip_suffix(":443"), host.strip_suffix(":80")) {
        ("https", Some(h), _) | ("http", _, Some(h)) => h.to_string(),
        _ => host,
    };
    format!("{}://{host}", scheme.to_ascii_lowercase())
}

/// What Chrome's events say, kept in the order they came and in constant memory.
pub struct Watch {
    /// `scheme:` of every scheme the config lists: a link to any of them is the VPN client's.
    prefixes: Vec<String>,
    /// The main frame's committed document's origin and the main frame's id, from `Page.frameNavigated`.
    pub doc_origin: String,
    main_frame: String,
    main_target: String,
    seen_nav: bool,
    /// The portal's origin and the ones the main frame may be on after button 1 (the portal's and the sign-in ones).
    portal: String,
    allowed: Vec<String>,
    /// From button 1: a main-frame commit off `allowed`, or on `about:`, `blob:` or `data:`, is a fault.
    armed: bool,
    /// The first fault the stream showed (a fixed text); it stays.
    pub fault: Option<&'static str>,
    /// Child frames whose document is not from the portal's origin, by frame id (removed when they leave or move to the portal).
    foreign_frames: Vec<String>,
    /// Frames Chrome keeps in another process (`iframe` targets): a page's frame tree does not show them, and one is another site's by
    /// construction. By target id, removed when the target goes.
    iframe_targets: Vec<String>,
    /// The main frame's document requests: the request id and whether its redirect chain has left the portal.
    chains: VecDeque<(String, bool)>,
    /// A frame from another origin has been in the current main document at any moment since it committed; only the next main-frame
    /// commit clears it. A link while it is set is refused.
    foreign_seen: bool,
    /// Every child frame of the current main document (frames and `iframe` targets), by id, with its kind (up to `MAX_LINKS`).
    frames_now: Vec<(String, FrameKind)>,
    /// The portal's own frames beyond the cap of `frames_now`, only counted.
    same_over: usize,
    /// The frames of each earlier main document since button 1 (for `vpn inspect`).
    frame_log: Vec<Vec<FrameKind>>,
    logging: bool,
    /// The loader ids that the helper's own `Page.navigate` calls returned (the last `MAX_OWN_LOADERS`): a main-frame commit of `about:blank`
    /// with one of them is the helper's own cancel, and the only about:blank that is. Chrome answers the call before it sends the commit.
    own_loaders: VecDeque<String>,
    /// More than one different link was asked for since the links were last dropped.
    multi: bool,
    pub links: VecDeque<Link>,
    /// Links asked for before the run armed the watch (before button 1), and links asked for by a frame that is not the main one (counts).
    /// (distinct links, by address, up to `MAX_LINKS`; a navigation and its request are one).
    early_links: Vec<String>,
    frame_links: Vec<String>,
    /// Distinct external schemes seen that are not listed, and frames from another site (by id, with whether on the portal page).
    other_schemes: Vec<String>,
    cross_frames: Vec<(String, bool)>,
    downloads: u32,
    /// New windows whose address is the link: closed by the browser, so Chrome never acts on them.
    popups: Vec<String>,
    pub cert_error: bool,
}

impl Watch {
    pub fn new(schemes: &[&str]) -> Watch {
        Watch {
            prefixes: schemes.iter().map(|s| format!("{s}:")).collect(),
            doc_origin: String::new(),
            main_frame: String::new(),
            main_target: String::new(),
            seen_nav: false,
            portal: String::new(),
            allowed: Vec::new(),
            armed: false,
            fault: None,
            foreign_frames: Vec::new(),
            iframe_targets: Vec::new(),
            foreign_seen: false,
            own_loaders: VecDeque::new(),
            frames_now: Vec::new(),
            same_over: 0,
            frame_log: Vec::new(),
            logging: false,
            chains: VecDeque::new(),
            multi: false,
            links: VecDeque::new(),
            early_links: Vec::new(),
            other_schemes: Vec::new(),
            cross_frames: Vec::new(),
            downloads: 0,
            frame_links: Vec::new(),
            popups: Vec::new(),
            cert_error: false,
        }
    }

    /// The origins the run knows: the portal's, and the ones the main frame may be on besides it.
    pub fn know_origins(&mut self, portal: &str, allowed: &[String]) {
        self.portal = portal.to_string();
        self.allowed = allowed.to_vec();
    }

    /// From now on a main-frame commit off the known origins is a fault.
    pub fn arm(&mut self) {
        self.armed = true;
        self.logging = true;
    }

    /// A foreign frame was in the current main document at some point.
    pub fn foreign_seen(&self) -> bool {
        self.foreign_seen
    }

    /// The frames of each main document from button 1 on, the current one last.
    pub fn frame_report(&self) -> Vec<Vec<FrameKind>> {
        let mut v = self.frame_log.clone();
        let mut now: Vec<FrameKind> = self.frames_now.iter().map(|f| f.1).collect();
        now.extend(std::iter::repeat_n(FrameKind::Same, self.same_over));
        v.push(now);
        v
    }

    fn kind_of(&self, origin: &str) -> FrameKind {
        if origin == self.portal {
            FrameKind::Same
        } else if self.allowed.iter().any(|o| o == origin) {
            FrameKind::SignIn
        } else {
            FrameKind::Other
        }
    }

    /// A frame (or `iframe` target) of the current document: kept by id; one from another origin sets `foreign_seen`.
    fn frame_seen(&mut self, id: &str, kind: FrameKind) {
        self.frames_now.retain(|f| f.0 != id);
        if self.frames_now.len() >= MAX_LINKS {
            // the portal's own frames past the cap cost nothing (they are only counted); another site's are a fault
            if kind == FrameKind::Same {
                self.same_over += 1;
            } else {
                self.fail(FAULT_FRAMES);
            }
        } else {
            self.frames_now.push((id.to_string(), kind));
        }
        if kind != FrameKind::Same {
            self.foreign_seen = true;
        }
        if kind == FrameKind::Other && self.cross_frames.len() < MAX_LINKS && !self.cross_frames.iter().any(|c| c.0 == id) {
            self.cross_frames.push((id.to_string(), self.doc_origin == self.portal));
        }
    }

    /// The run's link was taken: what the page does next no longer matters.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// The loader id that a `Page.navigate` of the helper's own returned.
    pub fn own_loader(&mut self, id: &str) {
        if self.own_loaders.len() >= MAX_OWN_LOADERS {
            self.own_loaders.pop_front();
        }
        self.own_loaders.push_back(id.to_string());
    }

    /// How many distinct links were asked for before the watch was armed (before button 1), and from a frame that is not the main one.
    pub fn counts(&self) -> Counts {
        let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX); // fallback: a count past u32 is shown as the largest
        Counts {
            links_before_button_1: n(self.early_links.len()),
            links_from_frames: n(self.frame_links.len()),
            other_schemes: n(self.other_schemes.len()),
            downloads: self.downloads,
            cross_site_frames_portal: n(self.cross_frames.iter().filter(|c| c.1).count()),
            cross_site_frames_signin: n(self.cross_frames.iter().filter(|c| !c.1).count()),
        }
    }

    /// Drops the links seen so far.
    pub fn forget_links(&mut self) {
        self.links.clear();
        self.multi = false;
    }

    pub fn multi(&self) -> bool {
        self.multi
    }

    fn fail(&mut self, why: &'static str) {
        self.fault.get_or_insert(why);
    }

    /// Whether the address is a link of a listed scheme.
    fn is_link(&self, url: &str) -> bool {
        self.prefixes.iter().any(|p| url.starts_with(p.as_str()))
    }

    fn link(&mut self, url: &str, main: bool, via: Arrival, chain_ok: bool) {
        if !self.is_link(url) {
            if let Some(sc) = scheme_of(url).filter(|_| is_external(url)) {
                if self.other_schemes.len() < MAX_LINKS && !self.other_schemes.contains(&sc) {
                    self.other_schemes.push(sc);
                }
            }
            return;
        }
        let url: String = url.chars().take(MAX_LINK).collect();
        for (yes, list) in [(!self.armed, &mut self.early_links), (!main, &mut self.frame_links)] {
            if yes && list.len() < MAX_LINKS && !list.contains(&url) {
                list.push(url.clone());
            }
        }
        if self.links.front().is_some_and(|l| l.url != url) {
            self.multi = true;
        }
        let foreign = self.foreign_seen || !self.foreign_frames.is_empty() || !self.iframe_targets.is_empty();
        if self.links.len() >= MAX_LINKS {
            self.links.pop_front();
        }
        self.links.push_back(Link { url, origin: self.doc_origin.clone(), main, via, chain_ok, foreign });
    }

    /// Takes one event, in arrival order. `child`: it came on the session of a frame target (an out-of-process frame), not the page's own:
    /// only the navigations and requests it asks for are read, as a frame's, never as the main frame's.
    pub fn event(&mut self, e: &Json, child: bool) {
        let Some(method) = e.get("method").and_then(Json::as_str) else { return };
        let p = e.get("params");
        if child && !matches!(method, "Page.frameRequestedNavigation" | "Network.requestWillBeSent") {
            return;
        }
        let text = |o: Option<&Json>, k: &str| o.and_then(|x| x.get(k)).and_then(Json::as_str).map(str::to_string);
        match method {
            "Page.frameNavigated" => {
                let f = p.and_then(|p| p.get("frame"));
                let (id, origin, url) = (text(f, "id"), text(f, "securityOrigin"), text(f, "url").unwrap_or_default()); // fallback: a frame with no url is judged by its origin alone
                let loader = text(f, "loaderId").unwrap_or_default(); // fallback: a frame with no loader id is none of the helper's own
                if f.is_some_and(|f| f.get("parentId").is_none()) {
                    if let (Some(id), Some(origin)) = (id, origin) {
                        let own_blank = url == "about:blank" && !loader.is_empty() && self.own_loaders.contains(&loader);
                        if self.armed && !own_blank && (!self.allowed.contains(&origin) || ["about:", "blob:", "data:", "javascript:"].iter().any(|s| url.starts_with(s))) {
                            self.fail(FAULT_COMMIT);
                        }
                        // a new main document: the frames of the old one went with it (a page kept for the back button does not count)
                        if self.logging && self.seen_nav {
                            if self.frame_log.len() >= MAX_LINKS {
                                self.fail(FAULT_FRAMES);
                            } else {
                                let mut done: Vec<FrameKind> = self.frames_now.iter().map(|f| f.1).collect();
                                done.extend(std::iter::repeat_n(FrameKind::Same, self.same_over));
                                self.frame_log.push(done);
                            }
                        }
                        self.frames_now.clear();
                        self.same_over = 0;
                        self.foreign_frames.clear();
                        // `iframe_targets` stays: the old document's frame may still run (`pagehide`) and `targetDestroyed` removes it
                        self.foreign_seen = false;
                        self.main_frame = id;
                        // a document with no origin of its own (about:blank, data:) reads as "null" in the page, and so it does here
                        self.doc_origin = if origin.is_empty() || origin == "://" { "null".to_string() } else { origin };
                        self.seen_nav = true;
                    }
                } else if let (Some(id), Some(origin)) = (id, origin) {
                    // a child frame: only the ones from another origin than the portal's are kept, so a flood of frames costs nothing
                    self.foreign_frames.retain(|x| *x != id);
                    let kind = self.kind_of(&origin);
                    self.frame_seen(&id, kind);
                    if !self.portal.is_empty() && origin != self.portal {
                        if self.foreign_frames.len() >= MAX_LINKS {
                            self.fail(FAULT_FRAMES);
                        } else {
                            self.foreign_frames.push(id);
                        }
                    }
                }
            }
            "Page.frameDetached" => {
                if let Some(id) = text(p, "frameId") {
                    self.foreign_frames.retain(|x| *x != id);
                    self.frames_now.retain(|f| f.0 != id);
                }
            }
            "Page.frameRequestedNavigation" => {
                if let (Some(frame), Some(url)) = (text(p, "frameId"), text(p, "url")) {
                    let main = !child && frame == self.main_frame;
                    self.link(&url, main, Arrival::Direct, true);
                }
            }
            "Network.requestWillBeSent" => {
                if let Some(url) = text(p.and_then(|p| p.get("request")), "url") {
                    let main = !child && text(p, "frameId").is_some_and(|f| f == self.main_frame);
                    let via = if p.is_some_and(|p| p.get("redirectResponse").is_some()) { Arrival::Redirect } else { Arrival::Direct };
                    // the main frame's document requests: a chain is clean while each of its hops is on the portal
                    let mut chain_ok = true;
                    if main && !self.portal.is_empty() && (text(p, "type").as_deref() == Some("Document") || self.is_link(&url)) {
                        let id = text(p, "requestId").unwrap_or_default(); // fallback: a request with no id is its own chain
                        let prev = self.chains.iter().find(|c| c.0 == id).is_none_or(|c| c.1);
                        let own = self.is_link(&url) || origin_of(&url) == self.portal;
                        chain_ok = prev && own;
                        if !self.is_link(&url) {
                            self.chains.retain(|c| c.0 != id);
                            if self.chains.len() >= MAX_LINKS {
                                self.chains.pop_front();
                            }
                            self.chains.push_back((id, chain_ok));
                        }
                    }
                    self.link(&url, main, via, chain_ok);
                }
            }
            "Target.targetDestroyed" => {
                if let Some(id) = text(p, "targetId") {
                    self.iframe_targets.retain(|x| *x != id);
                    self.frames_now.retain(|f| f.0 != id);
                }
            }
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let ti = p.and_then(|p| p.get("targetInfo"));
                if text(ti, "type").as_deref() == Some("iframe") {
                    if let Some(id) = text(ti, "targetId") {
                        let kind = self.kind_of(&origin_of(&text(ti, "url").unwrap_or_default())); // fallback: a target with no url is another site's
                        self.frame_seen(&id, if kind == FrameKind::Same { FrameKind::Other } else { kind });
                        if !self.iframe_targets.contains(&id) {
                            if self.iframe_targets.len() >= MAX_LINKS {
                                self.fail(FAULT_FRAMES);
                            } else {
                                self.iframe_targets.push(id);
                            }
                        }
                    }
                }
                if let (Some(url), Some(id)) = (text(ti, "url"), text(ti, "targetId")) {
                    if id != self.main_target && !self.main_target.is_empty() && text(ti, "type").is_some_and(|t| t == "page") {
                        // any page but the one tab: the run fails (and the window is closed, so Chrome never acts on what is in it)
                        self.fail(FAULT_TARGET);
                        if self.popups.len() < MAX_LINKS && !self.popups.contains(&id) {
                            self.popups.push(id);
                        }
                        let main = text(ti, "openerFrameId").is_some_and(|f| f == self.main_frame);
                        self.link(&url, main, Arrival::NewTarget, true);
                    }
                }
            }
            "Browser.downloadWillBegin" => self.downloads = self.downloads.saturating_add(1),
            "Network.loadingFailed" if text(p, "errorText").is_some_and(|t| t.contains("ERR_CERT")) => self.cert_error = true,
            _ => {}
        }
    }
}

/// What the reader thread and the caller both write to: Chrome's input, and the page's session (the reader thread cancels a link's
/// navigation at once, without waiting for the caller's next look).
struct Shared {
    out: Box<dyn Write + Send>,
    session: String,
    /// The one tab's target id: any other page target is closed at once.
    main_target: String,
    /// The reader thread's own call count (its ids are `READER_ID_BASE` plus this).
    own_calls: i64,
    /// A link was cancelled: the page is sent to `about:blank` every `CANCEL_EVERY_MS` until Chrome ends.
    cancelling: bool,
}

/// How often the reader side sends the page to `about:blank` again once a link was cancelled, until Chrome ends: Chrome's dialog can show
/// long after the request (a busy page, a redirect), and only a navigation that starts after the dialog exists takes it down.
const CANCEL_EVERY_MS: u64 = 200;

/// Ids of the reader thread's own calls: far above the caller's, so no answer is taken for another's. Chrome reads an id as a 32-bit
/// integer: a larger one is refused with no answer (found in a real-Chrome run: the cancel did nothing), so the base stays below `i32::MAX`.
const READER_ID_BASE: i64 = 1 << 30;

/// What the reader thread does when an event asks for an external address (a scheme that is not Chrome's own: the "Open ...?" dialog
/// is Chrome's, and shows about 50 ms or more after the request; the page is taken away from it): the page goes to `about:blank`, or a
/// window opened with the link is closed. A frame target that attaches gets its domains turned on (so its own requests are seen). Returns
/// the text to write (messages end in a zero byte each) and whether the page is to be sent to `about:blank` over and over.
fn cancel_call(j: &Json, session: &str, main_target: &str, n: i64) -> Option<(Vec<u8>, bool)> {
    let method = j.get("method").and_then(Json::as_str)?;
    let p = j.get("params")?;
    let external = |u: Option<&str>| u.is_some_and(is_external);
    let call = |m: &str, params: Json, sess: Option<&str>| {
        let mut v = vec![("id".to_string(), Json::int(n)), ("method".to_string(), Json::str(m)), ("params".to_string(), params)];
        if let Some(sess) = sess {
            v.push(("sessionId".to_string(), Json::str(sess)));
        }
        let mut t = Json::Obj(v).write().into_bytes();
        t.push(0);
        t
    };
    let blank = || Some((call("Page.navigate", Json::Obj(vec![("url".into(), Json::str("about:blank"))]), Some(session)), true));
    match method {
        "Page.frameRequestedNavigation" if external(p.get("url").and_then(Json::as_str)) && !session.is_empty() => blank(),
        "Network.requestWillBeSent" if external(p.get("request").and_then(|r| r.get("url")).and_then(Json::as_str)) && !session.is_empty() => blank(),
        "Target.attachedToTarget" => {
            // an out-of-process frame: its events come on its own session once its Page and Network domains are on (and its own frames attach too)
            let ti = p.get("targetInfo")?;
            let sid = p.get("sessionId").and_then(Json::as_str)?;
            if ti.get("type").and_then(Json::as_str) != Some("iframe") {
                return None;
            }
            let mut t = call("Page.enable", Json::Obj(vec![]), Some(sid));
            t.extend(call("Network.enable", Json::Obj(vec![]), Some(sid)));
            let attach = Json::Obj(vec![("autoAttach".into(), Json::Bool(true)), ("waitForDebuggerOnStart".into(), Json::Bool(false)), ("flatten".into(), Json::Bool(true))]);
            t.extend(call("Target.setAutoAttach", attach, Some(sid)));
            Some((t, false))
        }
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            let ti = p.get("targetInfo")?;
            // any page target but the one tab (a window a page opened, with the link or without: Chrome's dialog for a link that a
            // window.open gives shows in that window and no event names the link) is closed; the run fails on it as well
            let other = ti.get("targetId").and_then(Json::as_str).is_some_and(|t| !main_target.is_empty() && t != main_target);
            if (other || (external(ti.get("url").and_then(Json::as_str)) && ti.get("targetId").and_then(Json::as_str) != Some(main_target))) && ti.get("type").and_then(Json::as_str) == Some("page") {
                Some((call("Target.closeTarget", Json::Obj(vec![("targetId".into(), ti.get("targetId")?.clone())]), None), false))
            } else {
                None
            }
        }
        _ => None, // fallback: any other event asks for nothing external, so nothing is cancelled
    }
}

/// The thread that keeps sending the page to `about:blank` once a link was cancelled, until Chrome ends (the write fails) or the `Cdp` is
/// dropped (the weak pointer is gone).
fn keep_cancelling(shared: std::sync::Weak<std::sync::Mutex<Shared>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(CANCEL_EVERY_MS));
        let Some(shared) = shared.upgrade() else { return };
        let mut g = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner); // fallback: a poisoned lock still holds the writer, which is only written to
        if !g.cancelling || g.session.is_empty() {
            continue;
        }
        g.own_calls += 1;
        let n = READER_ID_BASE + g.own_calls;
        let call = Json::Obj(vec![
            ("id".into(), Json::int(n)),
            ("method".into(), Json::str("Page.navigate")),
            ("params".into(), Json::Obj(vec![("url".into(), Json::str("about:blank"))])),
            ("sessionId".into(), Json::str(&g.session)),
        ]);
        let mut t = call.write().into_bytes();
        t.push(0);
        // fallback: a write that fails (Chrome has gone) ends this thread; the caller sees the pipe end itself
        if g.out.write_all(&t).and_then(|()| g.out.flush()).is_err() {
            return;
        }
    });
}

pub struct Cdp {
    shared: std::sync::Arc<std::sync::Mutex<Shared>>,
    /// Events of a rule kind that were too large to read and could not carry a navigation: dropped, counted here.
    dropped: std::sync::Arc<std::sync::atomic::AtomicU32>,
    rx: Receiver<Result<Json, String>>,
    /// The page's session: an event on another session is a frame target's.
    main_session: String,
    next: i64,
    pub watch: Watch,
}

impl Cdp {
    /// `input` is Chrome's output (its fd 4), `output` goes to Chrome's input (fd 3). A thread reads `input` until it ends. `scheme` is the
    /// hand-off link's: only events that name it are kept besides the ones about the main frame and certificates.
    pub fn new(mut input: impl Read + Send + 'static, output: impl Write + Send + 'static, schemes: &[&str]) -> Cdp {
        let (tx, rx) = sync_channel(CHANNEL_DEPTH);
        let want: Vec<String> = schemes.iter().map(|s| format!("{s}:")).collect();
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Shared { out: Box::new(output), session: String::new(), main_target: String::new(), own_calls: 0, cancelling: false }));
        let reader_shared = shared.clone();
        keep_cancelling(std::sync::Arc::downgrade(&shared));
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let reader_dropped = dropped.clone();
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 65536];
            loop {
                let n = match input.read(&mut chunk) {
                    Ok(0) => {
                        // fallback: the receiver may be gone at the end; nothing is lost then
                        let _ = tx.send(Err("Chrome closed the pipe".to_string()));
                        return;
                    }
                    Ok(n) => n,
                    // fallback: the read error's own text is not kept (it is an OS message); the run is told the pipe failed
                    Err(_) => {
                        // fallback: the receiver may be gone at the end; the error is sent when it is not
                        let _ = tx.send(Err("Chrome's pipe could not be read".to_string()));
                        return;
                    }
                };
                buf.extend_from_slice(&chunk[..n]);
                while let Some(i) = buf.iter().position(|&b| b == 0) {
                    let msg: Vec<u8> = buf.drain(..=i).collect();
                    let msg = &msg[..msg.len() - 1];
                    let response = msg.starts_with(b"{\"id\":");
                    // a main-frame navigation is never dropped nor skipped, however large: it tells where the main frame is, and a stale answer
                    // would let a link from another origin count as the portal's
                    let nav = has_method(msg, "Page.frameNavigated");
                    let rule_kind = RULE_EVENTS.iter().any(|m| has_method(msg, m));
                    if !response && !nav && msg.len() > MAX_EVENT && rule_kind {
                        if big_event_fails(msg, &want) {
                            // an event that can carry a navigation and cannot be read whole: dropping it could let a fault pass
                            // fallback: the receiver may be gone at the end; the error is sent when it is not
                            let _ = tx.send(Err(EVENT_TOO_BIG.to_string()));
                            return;
                        }
                        reader_dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        continue;
                    }
                    if !response && !nav && (msg.len() > MAX_EVENT || !wanted_event(msg, &want)) {
                        continue; // an event nobody reads: dropped unparsed
                    }
                    let parsed = std::str::from_utf8(msg).map_err(|_| "Chrome sent text that is not UTF-8".to_string()).and_then(json::parse_lossy);
                    match parsed {
                        Ok(j) => {
                            // the link's navigation is cancelled here, before the event is queued: the caller reads it later
                            if !response {
                                let mut g = reader_shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner); // fallback: a poisoned lock still holds the writer, which is only written to
                                g.own_calls += 1;
                                let n = READER_ID_BASE + g.own_calls;
                                if let Some((t, again)) = cancel_call(&j, &g.session, &g.main_target, n) {
                                    // fallback: a write that fails shows at the caller's next call, which gets no answer
                                    let ok = g.out.write_all(&t).and_then(|()| g.out.flush()).is_ok();
                                    if ok && again {
                                        g.cancelling = true;
                                    }
                                }
                            }
                            // fallback: the receiver is gone once the browser is closed; the reader then ends
                            if tx.send(Ok(j)).is_err() {
                                return;
                            }
                        }
                        // a response, a navigation or an event of a rule kind that cannot be read is an error; another event that cannot be read
                        // is dropped (a lone surrogate in a page's text is not unreadable: it was replaced)
                        Err(e) if response || nav => {
                            // fallback: the receiver may be gone at the end; the error is sent when it is not
                            let _ = tx.send(Err(e));
                            return;
                        }
                        Err(_) if rule_kind => { // fallback: the unreadable text is not kept, the run is told it was unreadable
                            // fallback: the receiver may be gone at the end; the error is sent when it is not
                            let _ = tx.send(Err(EVENT_UNREADABLE.to_string()));
                            return;
                        }
                        // fallback: an event nobody can read is dropped, as the ones nobody wants are
                        Err(_) => {}
                    }
                }
                if buf.len() > MAX_MESSAGE {
                    // fallback: the receiver may be gone at the end; the error is sent when it is not
                    let _ = tx.send(Err("Chrome sent a message over 16 MB".to_string()));
                    return;
                }
            }
        });
        Cdp { shared, rx, main_session: String::new(), next: 0, watch: Watch::new(schemes), dropped }
    }

    /// How many large events no rule could need were dropped.
    pub fn dropped(&self) -> u32 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Tells the reader thread which session and target are the page's.
    pub fn set_session(&mut self, session: &str, main_target: &str) {
        let mut g = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner); // fallback: a poisoned lock still holds the session text
        g.session = session.to_string();
        g.main_target = main_target.to_string();
        self.main_session = session.to_string();
    }

    /// An event goes into the watch at once, in the order it arrived; nothing is queued, so a flood cannot push an important one out.
    fn keep(&mut self, m: Json) {
        if m.get("method").is_some() {
            let child = m.get("sessionId").and_then(Json::as_str).is_some_and(|s| !s.is_empty() && s != self.main_session);
            self.watch.event(&m, child);
        } else if m.get("id").and_then(Json::as_i64).is_some_and(|i| i > READER_ID_BASE) {
            // the answer to one of the reader thread's own `Page.navigate` calls: its loader id marks the commit as the helper's own
            self.note_loader(&m);
        }
    }

    fn note_loader(&mut self, m: &Json) {
        if let Some(l) = m.get("result").and_then(|r| r.get("loaderId")).and_then(Json::as_str) {
            self.watch.own_loader(l);
        }
    }

    /// One call and its answer; messages that arrive meanwhile and are not the answer go to the watch.
    pub fn call(&mut self, method: &str, params: Json, session: Option<&str>) -> Result<Json, String> {
        self.call_within(method, params, session, CALL_WAIT)
    }

    pub fn call_within(&mut self, method: &str, params: Json, session: Option<&str>, wait: Duration) -> Result<Json, String> {
        self.next += 1;
        let id = self.next;
        let mut m = vec![("id".to_string(), Json::int(id)), ("method".to_string(), Json::str(method)), ("params".to_string(), params)];
        if let Some(s) = session {
            m.push(("sessionId".to_string(), Json::str(s)));
        }
        let mut text = Json::Obj(m).write().into_bytes();
        text.push(0);
        {
            let mut g = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner); // fallback: a poisoned lock still holds the writer, which is only written to
            g.out.write_all(&text).and_then(|()| g.out.flush()).map_err(|_| format!("{method}: Chrome's pipe could not be written"))?;
        }
        let start = Instant::now();
        loop {
            let left = wait.checked_sub(start.elapsed()).ok_or_else(|| format!("{method}: no answer from Chrome in time"))?;
            let msg = match self.rx.recv_timeout(left) {
                Ok(m) => m?,
                Err(RecvTimeoutError::Timeout) => return Err(format!("{method}: no answer from Chrome in time")),
                Err(RecvTimeoutError::Disconnected) => return Err(format!("{method}: the pipe reader ended")),
            };
            if msg.get("id").and_then(Json::as_i64) == Some(id) {
                self.note_loader(&msg); // the loader id of a navigation of the helper's own
                if let Some(e) = msg.get("error") {
                    // only the error's code, a number: its message may quote the page. The message is read, not kept, to tell that the
                    // page changed under the call (code -32000, or a context that is gone): the fixed `LOST` ends the text then.
                    let code = e.get("code").and_then(Json::as_i64);
                    let gone = e.get("message").and_then(Json::as_str).is_some_and(|m| m.contains("context was destroyed") || m.contains("Cannot find context"));
                    let lost = if code == Some(-32000) || gone { LOST } else { "" };
                    return Err(match code {
                        Some(c) => format!("{method}: Chrome answered with error code {c}{lost}"),
                        None => format!("{method}: Chrome answered with an error{lost}"),
                    });
                }
                return msg.get("result").cloned().ok_or_else(|| format!("{method}: the answer has no result"));
            }
            self.keep(msg);
        }
    }

    /// Takes in every message waiting; an error means the pipe has ended.
    pub fn pump(&mut self) -> Result<(), String> {
        loop {
            match self.rx.try_recv() {
                Ok(m) => {
                    let m = m?;
                    self.keep(m);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err("the pipe reader ended".into()),
            }
        }
    }

    /// Blocks until the pipe ends (Chrome exited, or closed it) or `limit` passes; true if it ended.
    pub fn wait_end(&mut self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return true, // fallback: any end of the pipe, error or not, is the end this waits for
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return false,
            }
        }
    }
}

/// The JavaScript helpers every script starts with. `vis(e)`: the element takes room on the page and is not hidden (a `position:fixed`
/// element has no `offsetParent`, so that is not used). `all(sel, root, frames)`: matches in the document and in every open shadow root
/// (closed ones cannot be seen), and, when `frames` is true, in every same-origin iframe (a cross-origin one cannot be read from here).
const PRELUDE: &str = "const vis = e => { const w = e.ownerDocument.defaultView; if (!w) return false; const s = w.getComputedStyle(e); return e.getClientRects().length > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };\
 const all = (sel, root = document, frames = false) => { let out = [...root.querySelectorAll(sel)]; for (const h of root.querySelectorAll('*')) { if (h.shadowRoot) out = out.concat(all(sel, h.shadowRoot, frames)); if (frames && (h.localName === 'iframe' || h.localName === 'frame')) { let d = null; try { d = h.contentDocument; } catch (e) {} if (d) out = out.concat(all(sel, d, frames)); } } return out; };";

/// The password detector (best effort, README): `type` in any case, `autocomplete=current-password` on any input, in the document, in open
/// shadow roots and in same-origin iframes.
/// How often one look at the page is repeated when a commit landed between the script and the stream.
const PAGE_LOOK_TRIES: u32 = 5;

const PASSWORD_SCRIPT: &str = "all('input[type=\"password\" i],input[autocomplete~=\"current-password\" i]', document, true).some(vis)";

/// A script that tells whether a visible button (or link) carries exactly this text, as `find`'s result (an element or undefined).
fn find_button(text: &str) -> String {
    format!(
        "all('button,a,input[type=button],input[type=submit],[role=button]').find(e => (e.innerText||e.value||'').replace(/\\s+/g,' ').trim() === {} && vis(e))",
        Json::str(text).write()
    )
}

fn origin_is(origin: &str) -> String {
    format!("location.origin === {}", Json::str(origin).write())
}

/// Chrome's own error codes for a failed navigation are `net::ERR_NAME`; anything else is not repeated.
fn net_error(t: &str) -> Option<&str> {
    let ok = t.strip_prefix("net::ERR_").is_some_and(|r| !r.is_empty() && r.len() < 50 && r.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'));
    ok.then_some(t)
}

pub struct CdpBrowser<P: ChromeProc> {
    cdp: Cdp,
    proc: P,
    session: String,
    /// `CLOSE_WAIT`; a test shortens it.
    pub close_wait: Duration,
    /// `CALL_WAIT`; a test shortens it.
    pub call_wait: Duration,
    /// When the run's time (`vpn::RUN_LIMIT`, from the worker's start) is used up: no call waits past it.
    pub deadline: Instant,
    /// Scripts whose page changed under them (counted, and looked at again by the caller).
    lost: u32,
}

impl<P: ChromeProc> CdpBrowser<P> {
    /// Finds Chrome's first page, attaches to it and turns on its page, network and target events. `left` is what is left of the run's time.
    pub fn connect(cdp: Cdp, proc: P, left: Duration) -> Result<CdpBrowser<P>, String> {
        let mut b = CdpBrowser { cdp, proc, session: String::new(), close_wait: CLOSE_WAIT, call_wait: CALL_WAIT, deadline: Instant::now() + left, lost: 0 };
        b.call_wait = START_CALL_WAIT;
        let started = b.setup();
        b.call_wait = CALL_WAIT;
        if let Err(e) = started {
            // the Chrome the helper started must not outlive a failed start: it would hold the profile
            if let Err(t) = b.proc.terminate() {
                return Err(format!("{e}; and Chrome could not be ended: {t}"));
            }
            return Err(e);
        }
        Ok(b)
    }

    /// Finds the one tab, attaches to it and turns on what the run reads.
    fn setup(&mut self) -> Result<(), String> {
        let b = self;
        let start = Instant::now();
        let target = loop {
            let r = b.call_browser("Target.getTargets", Json::Obj(vec![]))?;
            let found = match r.get("targetInfos") {
                Some(Json::Arr(a)) => a.iter().find(|t| t.get("type").and_then(Json::as_str) == Some("page")).and_then(|t| t.get("targetId")).and_then(Json::as_str).map(str::to_string),
                _ => return Err("Target.getTargets: the answer has no targetInfos".into()),
            };
            if let Some(id) = found {
                break id;
            }
            if start.elapsed() > TARGET_WAIT {
                return Err(format!("Chrome showed no page within {} s", TARGET_WAIT.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        b.cdp.watch.main_target = target.clone();
        let r = b.call_browser("Target.attachToTarget", Json::Obj(vec![("targetId".into(), Json::str(&target)), ("flatten".into(), Json::Bool(true))]))?;
        b.session = r.get("sessionId").and_then(Json::as_str).ok_or("Target.attachToTarget: the answer has no sessionId")?.to_string();
        let sess = b.session.clone();
        b.cdp.set_session(&sess, &target);
        b.call("Page.enable", Json::Obj(vec![]))?;
        b.call("Network.enable", Json::Obj(vec![]))?;
        // every frame target (an out-of-process frame is another site's) attaches to this session, so that its requests reach the reader, which
        // takes the page away from Chrome's dialog (a frame's link otherwise left it up to the run's end); no `--disable-site-isolation-trials`
        b.call("Target.setAutoAttach", Json::Obj(vec![("autoAttach".into(), Json::Bool(true)), ("waitForDebuggerOnStart".into(), Json::Bool(false)), ("flatten".into(), Json::Bool(true))]))?;
        // a page's download is refused (it would land in the user's Downloads folder); the attempts are counted
        b.call_browser("Browser.setDownloadBehavior", Json::Obj(vec![("behavior".into(), Json::str("deny")), ("eventsEnabled".into(), Json::Bool(true))]))?;
        b.call_browser("Target.setDiscoverTargets", Json::Obj(vec![("discover".into(), Json::Bool(true))]))?;
        let (id, origin) = b.frame()?;
        if !b.cdp.watch.seen_nav {
            b.cdp.watch.main_frame = id;
            b.cdp.watch.doc_origin = origin;
        }
        Ok(())
    }

    /// Whether any frame in the page's frame tree now has an origin other than `origin`, or Chrome holds a frame of the page in another
    /// process (the tree does not show those).
    fn foreign_frame_now(&mut self, origin: &str) -> Result<bool, String> {
        if self.cdp.watch.foreign_seen() || !self.cdp.watch.iframe_targets.is_empty() {
            return Ok(true);
        }
        let r = self.call("Page.getFrameTree", Json::Obj(vec![]))?;
        fn walk(node: &Json, origin: &str, top: bool) -> bool {
            let own = node.get("frame").and_then(|f| f.get("securityOrigin")).and_then(Json::as_str);
            if !top && own != Some(origin) {
                return true;
            }
            match node.get("childFrames") {
                Some(Json::Arr(kids)) => kids.iter().any(|k| walk(k, origin, false)),
                _ => false,
            }
        }
        let tree = r.get("frameTree").ok_or("Page.getFrameTree: the answer has no frame tree")?;
        Ok(walk(tree, origin, true))
    }

    /// What is left of the run's time; an error when none is.
    fn left(&self) -> Result<Duration, String> {
        let d = self.deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            return Err(format!("the whole run took longer than {} s", crate::vpn::RUN_LIMIT));
        }
        Ok(d)
    }

    /// A call on the page's session, waiting at most `call_wait` and never past the run's end.
    fn call(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let wait = self.left()?.min(self.call_wait);
        self.cdp.call_within(method, params, Some(&self.session), wait)
    }

    /// A call on the browser itself (no session).
    fn call_browser(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let wait = self.left()?.min(self.call_wait);
        self.cdp.call_within(method, params, None, wait)
    }

    /// The main frame's id and origin, as Chrome knows them.
    fn frame(&mut self) -> Result<(String, String), String> {
        let r = self.call("Page.getFrameTree", Json::Obj(vec![]))?;
        let f = r.get("frameTree").and_then(|t| t.get("frame")).ok_or("Page.getFrameTree: the answer has no frame")?;
        let id = f.get("id").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no id")?.to_string();
        let origin = f.get("securityOrigin").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no origin")?.to_string();
        Ok((id, origin))
    }

    /// Runs a script in an isolated world of the main frame; it must give true or false. `None`: the page navigated between the world
    /// being made and the script running (Chrome's -32000 or a lost context); that is counted, and the caller looks again.
    fn eval_bool(&mut self, body: &str) -> Result<Option<bool>, String> {
        match self.eval_json(body)? {
            Some(v) => v.as_bool().map(Some).ok_or_else(|| "Runtime.evaluate: the answer is not true or false".to_string()),
            None => Ok(None),
        }
    }

    /// As `eval_bool`, for a script whose value is any JSON value.
    fn eval_json(&mut self, body: &str) -> Result<Option<Json>, String> {
        let (frame, _) = self.frame()?;
        let w = self.call("Page.createIsolatedWorld", Json::Obj(vec![("frameId".into(), Json::str(&frame)), ("worldName".into(), Json::str("workstation-helper")), ("grantUniveralAccess".into(), Json::Bool(false))]));
        let w = match w {
            Ok(w) => w,
            Err(e) if is_lost(&e) => return Ok(self.lose()), // fallback: a page that changed under the call is counted and looked at again
            Err(e) => return Err(e),
        };
        let ctx = w.get("executionContextId").and_then(Json::as_i64).ok_or("Page.createIsolatedWorld: the answer has no context")?;
        let expression = format!("(() => {{ {PRELUDE} return {body}; }})()");
        let r = self.call("Runtime.evaluate", Json::Obj(vec![("expression".into(), Json::str(&expression)), ("contextId".into(), Json::int(ctx)), ("returnByValue".into(), Json::Bool(true))]));
        let r = match r {
            Ok(r) => r,
            Err(e) if is_lost(&e) => return Ok(self.lose()), // fallback: a page that changed under the call is counted and looked at again
            Err(e) => return Err(e),
        };
        if r.get("exceptionDetails").is_some() {
            return Err("Runtime.evaluate: the page check could not run".into());
        }
        r.get("result").and_then(|x| x.get("value")).cloned().map(Some).ok_or_else(|| "Runtime.evaluate: the answer has no value".to_string())
    }

    fn lose<T>(&mut self) -> Option<T> {
        self.lost += 1;
        None
    }

    /// The main frame's origin, as Chrome's frame tree has it (tests only: a run reads origin and password together in `page_look`).
    #[cfg(test)]
    fn main_origin(&mut self) -> Result<String, String> {
        Ok(self.frame()?.1)
    }

    #[cfg(test)]
    fn password_visible(&mut self) -> Result<bool, String> {
        self.look(PASSWORD_SCRIPT)
    }

    /// A look at the page: a lost context counts as "not seen now" (counted; the caller looks again at its next poll).
    fn look(&mut self, body: &str) -> Result<bool, String> {
        match self.eval_bool(body)? {
            Some(v) => Ok(v),
            None => Ok(false), // fallback: a page that changed under the look is counted and looked at again
        }
    }

    /// Takes in what Chrome has sent: the events go to the watch in their order.
    fn digest(&mut self) -> Result<(), String> {
        self.cdp.pump()
    }
}

impl<P: ChromeProc> Browser for CdpBrowser<P> {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        // the navigation and the first load get what is left of the run, not one call's 10 s: a slow page is not a failure
        let wait = self.left()?;
        let r = self.cdp.call_within("Page.navigate", Json::Obj(vec![("url".into(), Json::str(url))]), Some(&self.session), wait)?;
        match r.get("errorText").and_then(Json::as_str) {
            Some(e) if e.contains("ERR_CERT") => {
                self.cdp.watch.cert_error = true;
                Err("Page.navigate: a certificate error".into())
            }
            Some(e) => Err(match net_error(e) {
                Some(code) => format!("Page.navigate: {code}"),
                None => "Page.navigate: the navigation failed".into(),
            }),
            None => Ok(()),
        }
    }

    fn page_look(&mut self) -> Result<PageLook, String> {
        // one script gives the page's origin and whether it shows a password field, so both are of the same document; the origin is then
        // checked against the main document of Chrome's ordered events, and if a commit landed in between, the page is read again
        let body = format!("{{ o: location.origin, p: {PASSWORD_SCRIPT} }}");
        for _ in 0..PAGE_LOOK_TRIES {
            let Some(v) = self.eval_json(&body)? else { continue };
            let (Some(o), Some(p)) = (v.get("o").and_then(Json::as_str), v.get("p").and_then(Json::as_bool)) else {
                return Err("Runtime.evaluate: the answer is not an origin and a flag".into());
            };
            self.digest()?;
            if o == self.cdp.watch.doc_origin {
                return Ok(PageLook { origin: o.to_string(), password: p });
            }
            self.lost += 1;
            std::thread::sleep(Duration::from_millis(20));
            self.digest()?;
        }
        // fallback: a page that kept changing under the looks is counted, shown as the stream's document with no password, and looked at again at the next poll
        Ok(PageLook { origin: self.cdp.watch.doc_origin.clone(), password: false })
    }

    fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String> {
        self.look(&format!("{} && !!({})", origin_is(origin), find_button(text)))
    }

    fn press(&mut self, text: &str, origin: &str) -> Result<Press, String> {
        let script = format!("(() => {{ if (!({})) return false; const b = {}; if (!b) return false; b.click(); return true; }})()", origin_is(origin), find_button(text));
        Ok(match self.eval_bool(&script)? {
            Some(true) => Press::Pressed,
            Some(false) => Press::NotThere,
            None => Press::Lost,
        })
    }

    fn lost_contexts(&self) -> u32 {
        self.lost
    }

    fn dropped_events(&self) -> u32 {
        self.cdp.dropped()
    }

    fn counts(&self) -> Counts {
        self.cdp.watch.counts()
    }

    fn know_origins(&mut self, portal: &str, allowed: &[String]) -> Result<(), String> {
        self.digest()?;
        self.cdp.watch.know_origins(portal, allowed);
        Ok(())
    }

    fn guard_navigation(&mut self) -> Result<(), String> {
        self.digest()?;
        self.cdp.watch.arm();
        Ok(())
    }

    fn stray(&mut self) -> Result<Option<String>, String> {
        self.digest()?;
        Ok(self.cdp.watch.fault.map(str::to_string))
    }

    fn early_link(&mut self) -> Result<bool, String> {
        self.digest()?;
        Ok(!self.cdp.watch.links.is_empty())
    }

    fn forget_navigations(&mut self) -> Result<(), String> {
        self.digest()?;
        self.cdp.watch.forget_links();
        Ok(())
    }

    fn handoff_url(&mut self, origin: &str) -> Result<Option<Caught>, String> {
        self.digest()?;
        // a window opened by the page is closed whatever happens to its link, so that Chrome never acts on it
        let popups = std::mem::take(&mut self.cdp.watch.popups);
        for id in popups {
            // fallback: the window may be gone already; the fault it caused stays
            let _ = self.call_browser("Target.closeTarget", Json::Obj(vec![("targetId".into(), Json::str(&id))]));
        }
        if let Some(why) = self.cdp.watch.fault {
            return Err(why.to_string());
        }
        // each link is judged by the main-frame document committed before it in the event stream, never by where the page is now
        let Some(l) = self.cdp.watch.links.iter().find(|l| l.main && l.origin == origin).cloned() else { return Ok(None) };
        if self.cdp.watch.multi() {
            return Err(FAULT_MULTI.to_string());
        }
        if !l.chain_ok {
            return Err(FAULT_CHAIN.to_string());
        }
        // no frame from another origin may be in the page when the link arrives: from the event stream at the link, and from the page now
        if l.foreign || self.foreign_frame_now(origin)? {
            return Err(FAULT_FOREIGN.to_string());
        }
        let taken = Caught { url: l.url, how: l.via };
        self.cdp.watch.forget_links();
        // Chrome's own navigation to the link is cancelled, so that only the helper hands it over
        self.cdp.watch.disarm();
        self.call("Page.stopLoading", Json::Obj(vec![])).map_err(|_| "Chrome's own navigation to the link could not be stopped".to_string())?;
        self.call("Page.navigate", Json::Obj(vec![("url".into(), Json::str("about:blank"))])).map_err(|_| "Chrome's own navigation to the link could not be cancelled".to_string())?;
        // exactly one link: a different one that came with it, or right after, fails the run
        self.digest()?;
        if self.cdp.watch.links.iter().any(|x| x.url != taken.url) || self.cdp.watch.multi() {
            return Err(FAULT_MULTI.to_string());
        }
        if let Some(why) = self.cdp.watch.fault.filter(|w| *w != FAULT_COMMIT) {
            return Err(why.to_string());
        }
        Ok(Some(taken))
    }

    fn frame_report(&mut self) -> Result<Vec<Vec<FrameKind>>, String> {
        self.digest()?;
        Ok(self.cdp.watch.frame_report())
    }

    fn cookie_report(&mut self, now: i64) -> Result<CookieReport, String> {
        let a = self.call_browser("Storage.getCookies", Json::Obj(vec![]))?;
        let r = a.get("result").ok_or("Storage.getCookies gave no result")?;
        Ok(cookie_report(r, now, &self.cdp.watch.portal, &self.cdp.watch.allowed))
    }

    fn security_fault(&mut self) -> Result<bool, String> {
        self.digest()?;
        Ok(self.cdp.watch.cert_error)
    }

    fn close(&mut self) -> Result<(), String> {
        // Browser.close answers, then Chrome exits. Whatever goes wrong, a Chrome that is still there is ended by its own handle. It gets
        // what is left of the run's time, and at least a short grace, so that the run's end does not leave Chrome behind.
        // The ask and the wait for the process share one limit: the run's end plus `CLOSE_GRACE` at most, never the two added.
        let wait = self.close_wait.min(self.deadline.saturating_duration_since(Instant::now()).max(CLOSE_GRACE));
        let start = Instant::now();
        let asked = self.cdp.call_within("Browser.close", Json::Obj(vec![]), None, wait).map(|_| ());
        let ended = loop {
            if !self.proc.alive()? {
                break true;
            }
            if start.elapsed() > wait {
                break false;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if ended {
            return Ok(()); // an answer lost to Chrome exiting is the same success
        }
        self.proc.terminate()?;
        match asked {
            Ok(()) => Err(format!("Chrome (process {}) did not close in time and was ended", self.proc.pid())),
            Err(e) => Err(format!("Chrome (process {}) did not close ({e}) and was ended", self.proc.pid())),
        }
    }

    fn wait_closed(&mut self, secs: u64) -> bool {
        self.cdp.wait_end(Duration::from_secs(secs))
    }

    fn ended(&mut self) -> Result<bool, String> {
        Ok(!self.proc.alive()?)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Arc, Mutex};

    pub struct PipeR(pub Receiver<Vec<u8>>, pub Vec<u8>);
    impl Read for PipeR {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(v) => self.1 = v,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }
    pub struct PipeW(pub Sender<Vec<u8>>);
    impl Write for PipeW {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.send(b.to_vec()).map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string()))?;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub struct FakeProc(pub Arc<Mutex<bool>>, pub bool);
    impl ChromeProc for FakeProc {
        fn alive(&mut self) -> Result<bool, String> {
            Ok(self.1 || *self.0.lock().unwrap())
        }
        fn terminate(&mut self) -> Result<(), String> {
            *self.0.lock().unwrap() = false;
            self.1 = false;
            Ok(())
        }
        fn pid(&self) -> u32 {
            4242
        }
    }

    /// What the fake page shows and does.
    #[derive(Clone)]
    pub struct FakePage {
        pub password: bool,
        pub buttons: Vec<String>,
        pub origin: String,
        pub main_frame: String,
        /// The frame the navigation event names when a button is pressed.
        pub nav_frame: String,
        /// The text of a page exception returned by every script (None: scripts work).
        pub exception: Option<String>,
        /// Browser.close gets no answer and Chrome does not end.
        pub mute_close: bool,
        /// Events of no interest sent before each answer, and their size.
        pub flood: usize,
        pub nav_url: String,
        /// When set, these events are sent when a button is pressed, in this order, instead of the one navigation event.
        pub press_events: Vec<Json>,
        /// How long `Page.navigate` takes to answer.
        pub navigate_delay: Duration,
        /// The next this many `Runtime.evaluate` calls find the page changed (Chrome's -32000).
        pub lose_evals: u32,
        /// Origins of child frames the page holds (shown by `Page.getFrameTree`).
        pub child_origins: Vec<String>,
        /// Events sent when the browser is told to navigate (the helper's own `about:blank` after taking a link), before the answer.
        pub navigate_events: Vec<Json>,
        /// The origin a script sees (`location.origin`) when it is not the one the frame tree shows: a page that changed under the look.
        pub script_origin: Option<String>,
    }

    impl FakePage {
        pub fn new(pw: bool, buttons: &[&str]) -> FakePage {
            FakePage { password: pw, buttons: buttons.iter().map(|s| s.to_string()).collect(), origin: "https://portal.test".into(), main_frame: "MAIN".into(), nav_frame: "MAIN".into(), exception: None, mute_close: false, flood: 0, nav_url: "f5-vpn-test://h/?x".into(), press_events: Vec::new(), navigate_delay: Duration::ZERO, lose_evals: 0, child_origins: Vec::new(), navigate_events: Vec::new(), script_origin: None }
        }
    }

    pub type Rig = (CdpBrowser<FakeProc>, Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>, Arc<Mutex<FakePage>>);

    /// A fake Chrome: answers by method, keeps what it was asked, and sends a navigation event when a button is pressed.
    pub fn fake_chrome(page: Arc<Mutex<FakePage>>, asked: Arc<Mutex<Vec<String>>>, alive: Arc<Mutex<bool>>) -> (Cdp, FakeProc) {
        let (to_chrome, chrome_in) = std::sync::mpsc::channel::<Vec<u8>>();
        let (from_chrome, chrome_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let alive2 = alive.clone();
        std::thread::spawn(move || {
            let mut r = PipeR(chrome_in, Vec::new());
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let send = |v: Json| {
                let mut t = v.write().into_bytes();
                t.push(0);
                // fallback: the test may have ended and dropped the receiver
                let _ = from_chrome.send(t);
            };
            loop {
                let n = r.read(&mut chunk).unwrap();
                if n == 0 {
                    *alive2.lock().unwrap() = false;
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                while let Some(i) = buf.iter().position(|&b| b == 0) {
                    let msg: Vec<u8> = buf.drain(..=i).collect();
                    let m = json::parse(std::str::from_utf8(&msg[..msg.len() - 1]).unwrap()).unwrap();
                    let id = m.get("id").unwrap().as_i64().unwrap();
                    let method = m.get("method").unwrap().as_str().unwrap().to_string();
                    let params = m.get("params").unwrap().clone();
                    if i32::try_from(id).is_err() {
                        // Chrome reads an id as a 32-bit integer and refuses a larger one without an answer (seen in real Chrome 159)
                        asked.lock().unwrap().push(format!("REFUSED (id {id} does not fit 32 bits) {method}"));
                        continue;
                    }
                    asked.lock().unwrap().push(format!("{method} {}", params.write()));
                    let pg = page.lock().unwrap().clone();
                    for k in 0..pg.flood {
                        // a page that floods Chrome's events (history.pushState with a huge URL), and one with a lone surrogate
                        let url = "A".repeat(100_000);
                        send(Json::Obj(vec![("method".into(), Json::str("Page.navigatedWithinDocument")), ("params".into(), Json::Obj(vec![("url".into(), Json::str(&format!("{url}{k}")))]))]));
                    }
                    if pg.flood > 0 {
                        let mut raw = br#"{"method":"Page.javascriptDialogOpening","params":{"message":"\ud800"}}"#.to_vec();
                        raw.push(0);
                        let _ = from_chrome.send(raw); // fallback: the test may have ended
                    }
                    if method == "Browser.close" && pg.mute_close {
                        continue;
                    }
                    if method == "Page.navigate" {
                        std::thread::sleep(pg.navigate_delay);
                        for ev in &pg.navigate_events {
                            send(ev.clone());
                        }
                    }
                    if method == "Runtime.evaluate" && pg.lose_evals > 0 {
                        page.lock().unwrap().lose_evals -= 1;
                        send(Json::Obj(vec![("id".into(), Json::int(id)), ("error".into(), Json::Obj(vec![("code".into(), Json::int(-32000)), ("message".into(), Json::str("Cannot find context with specified id"))]))]));
                        continue;
                    }
                    let result = match method.as_str() {
                        "Target.getTargets" => Json::Obj(vec![("targetInfos".into(), Json::Arr(vec![Json::Obj(vec![("type".into(), Json::str("page")), ("targetId".into(), Json::str("T1"))])]))]),
                        "Target.attachToTarget" => Json::Obj(vec![("sessionId".into(), Json::str("S1"))]),
                        "Page.getFrameTree" => {
                            let kids: Vec<Json> = pg.child_origins.iter().enumerate().map(|(i, o)| Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str(&format!("K{i}"))), ("securityOrigin".into(), Json::str(o))]))])).collect();
                            Json::Obj(vec![("frameTree".into(), Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str(&pg.main_frame)), ("securityOrigin".into(), Json::str(&pg.origin))])), ("childFrames".into(), Json::Arr(kids))]))])
                        }
                        "Page.createIsolatedWorld" => Json::Obj(vec![("executionContextId".into(), Json::int(7))]),
                        "Runtime.evaluate" => {
                            let e = params.get("expression").unwrap().as_str().unwrap().to_string();
                            if let Some(t) = &pg.exception {
                                Json::Obj(vec![("exceptionDetails".into(), Json::Obj(vec![("text".into(), Json::str(t)), ("exception".into(), Json::Obj(vec![("description".into(), Json::str(t))]))]))])
                            } else {
                                if e.contains("o: location.origin") {
                                    send(Json::Obj(vec![("id".into(), Json::int(id)), ("result".into(), Json::Obj(vec![("result".into(), Json::Obj(vec![("type".into(), Json::str("object")), ("value".into(), Json::Obj(vec![("o".into(), Json::str(&pg.script_origin.clone().unwrap_or_else(|| pg.origin.clone()))), ("p".into(), Json::Bool(pg.password))]))]))]))]));
                                    continue;
                                }
                                let v = if e.contains("current-password") {
                                    pg.password
                                } else {
                                    let origin_ok = !e.contains("location.origin === ") || e.contains(&format!("location.origin === {}", Json::str(&pg.origin).write()));
                                    let wanted: Vec<&String> = pg.buttons.iter().filter(|t| e.contains(&Json::str(t).write())).collect();
                                    let pressing = e.contains("b.click()");
                                    if origin_ok && pressing && !wanted.is_empty() {
                                        if pg.press_events.is_empty() {
                                            send(Json::Obj(vec![
                                                ("method".into(), Json::str("Page.frameRequestedNavigation")),
                                                ("params".into(), Json::Obj(vec![("url".into(), Json::str(&pg.nav_url)), ("frameId".into(), Json::str(&pg.nav_frame)), ("reason".into(), Json::str("scriptInitiated"))])),
                                                ("sessionId".into(), Json::str("S1")),
                                            ]));
                                        }
                                        for ev in &pg.press_events {
                                            send(ev.clone());
                                        }
                                    }
                                    origin_ok && !wanted.is_empty()
                                };
                                Json::Obj(vec![("result".into(), Json::Obj(vec![("type".into(), Json::str("boolean")), ("value".into(), Json::Bool(v))]))])
                            }
                        }
                        "Browser.close" => {
                            *alive2.lock().unwrap() = false;
                            Json::Obj(vec![])
                        }
                        _ => Json::Obj(vec![]),
                    };
                    send(Json::Obj(vec![("id".into(), Json::int(id)), ("result".into(), result)]));
                }
            }
        });
        (Cdp::new(PipeR(chrome_out, Vec::new()), PipeW(to_chrome), &["f5-vpn-test"]), FakeProc(alive, false))
    }

    pub fn rig(page: FakePage) -> Rig {
        let page = Arc::new(Mutex::new(page));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(Mutex::new(true));
        let (cdp, proc) = fake_chrome(page.clone(), asked.clone(), alive.clone());
        (CdpBrowser::connect(cdp, proc, Duration::from_secs(300)).unwrap(), asked, alive, page)
    }

    const ORIGIN: &str = "https://portal.test";

    fn poll_link(b: &mut CdpBrowser<FakeProc>) -> Option<String> {
        for _ in 0..50 {
            if let Some(u) = b.handoff_url(ORIGIN).unwrap() {
                return Some(u.url);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn looks_presses_and_catches_the_handoff_from_the_main_frame() {
        let (mut b, asked, alive, _) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(!b.password_visible().unwrap());
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        assert!(!b.button_visible("Other", ORIGIN).unwrap());
        b.forget_navigations().unwrap();
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert_eq!(poll_link(&mut b).as_deref(), Some("f5-vpn-test://h/?x"));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None, "a hand-off URL is taken once");
        b.close().unwrap();
        assert!(!*alive.lock().unwrap());
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|a| a.starts_with("Page.enable")));
        assert!(asked.iter().all(|a| !a.contains("Input.") && !a.contains("insertText")), "nothing is typed: {asked:?}");
    }

    /// Fault 1: Chrome's own navigation to the link is cancelled when the helper takes the link.
    #[test]
    fn taking_the_link_cancels_chromes_own_navigation_to_it() {
        let (mut b, asked, _, _) = rig(FakePage::new(false, &["Tunnel"]));
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert!(poll_link(&mut b).is_some());
        let asked = asked.lock().unwrap();
        // the reader thread sends the page to about:blank the moment the link's event is read; taking the link then stops the load
        assert!(asked.iter().any(|a| a.starts_with("Page.stopLoading")), "stopLoading");
        assert!(asked.iter().any(|a| a.contains("Page.navigate") && a.contains("about:blank")), "about:blank");
        assert!(!asked.iter().any(|a| a.starts_with("REFUSED")), "a call Chrome would refuse: {asked:?}");
    }

    fn blank_commit(loader: &str) -> Json {
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str("MAIN")), ("loaderId".into(), Json::str(loader)), ("securityOrigin".into(), Json::str("://")), ("url".into(), Json::str("about:blank"))]))]))
    }

    /// A start that fails (here: Chrome's pipe is gone) ends the Chrome the helper started, so that it does not hold the profile (found
    /// under load: a Chrome that did not answer in time stayed alive and the wipe then failed on its files).
    #[test]
    fn a_failed_start_ends_the_chrome_it_started() {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        drop(rx); // every write to Chrome fails
        let (_keep, none) = std::sync::mpsc::channel::<Vec<u8>>();
        let alive = Arc::new(Mutex::new(true));
        let cdp = Cdp::new(PipeR(none, Vec::new()), PipeW(tx), &["f5-vpn-test"]);
        let err = CdpBrowser::connect(cdp, FakeProc(alive.clone(), true), Duration::from_secs(30)).err().expect("the start fails");
        assert!(!err.is_empty());
        assert!(!*alive.lock().unwrap(), "Chrome was left running after a failed start: {err}");
    }

    /// Review 6a.1, 6a.2: every external scheme is cancelled (not only the listed one), a frame target that attaches gets its domains turned on,
    /// and the cancel is the page's own `Page.navigate` repeated by the keeper.
    #[test]
    fn any_external_scheme_is_cancelled_and_a_frame_target_gets_its_domains() {
        for url in ["f5-epi://x/", "F5-VPN://x", "mailto:a@b", "ms-settings:", "zoommtg://x"] {
            assert!(is_external(url), "{url}");
            let (t, again) = cancel_call(&requested(url, "F"), "S1", "MAIN", 7).unwrap_or_else(|| panic!("{url} is not cancelled"));
            let t = String::from_utf8(t).unwrap();
            assert!(again && t.contains("Page.navigate") && t.contains("about:blank") && t.contains("\"S1\""), "{t}");
        }
        for url in ["http://a/", "https://a/", "about:blank", "blob:https://a/x", "data:text/html,x", "javascript:void(0)", "chrome-error://chromewebdata/", "file:///x", "view-source:http://a/", "/relative", "C%3A"] {
            assert!(!is_external(url), "{url}");
            assert!(cancel_call(&requested(url, "F"), "S1", "MAIN", 7).is_none(), "{url}");
        }
        let attach = |kind: &str| ev("Target.attachedToTarget", Json::Obj(vec![("sessionId".into(), Json::str("CHILD")), ("targetInfo".into(), Json::Obj(vec![("type".into(), Json::str(kind)), ("targetId".into(), Json::str("T9"))]))]));
        let (t, again) = cancel_call(&attach("iframe"), "S1", "MAIN", 7).unwrap();
        let t = String::from_utf8(t).unwrap();
        assert!(!again);
        for m in ["Page.enable", "Network.enable", "Target.setAutoAttach"] {
            assert!(t.contains(m), "{m} on the frame's session: {t}");
        }
        assert_eq!(t.matches("\"sessionId\":\"CHILD\"").count(), 3);
        assert!(cancel_call(&attach("service_worker"), "S1", "MAIN", 7).is_none());
        // the byte-level filter lets such an event through, whatever its scheme
        let raw = br#"{"method":"Page.frameRequestedNavigation","params":{"frameId":"F","url":"f5-epi://x/"}}"#;
        assert!(wanted_event(raw, &["f5-vpn-test:".to_string()]));
        let web = br#"{"method":"Page.frameRequestedNavigation","params":{"frameId":"F","url":"https://x/"}}"#;
        assert!(!wanted_event(web, &["f5-vpn-test:".to_string()]));
    }

    /// Review 6a.1, 6a.5, 6a.8: events on a frame target's session are read as a frame's (never as the main frame's), and the counts.
    #[test]
    fn a_frame_targets_events_are_a_frames_and_the_counts_are_kept() {
        let mut w = Watch::new(&["f5-vpn-test"]);
        w.know_origins(ORIGIN, &[ORIGIN.to_string(), SIGNIN.to_string()]);
        w.event(&navigated(ORIGIN), false);
        w.arm();
        // a child session's own root frame commits another site: not the main frame's commit
        w.event(&navigated_url("https://other.test", "https://other.test/"), true);
        assert_eq!(w.fault, None);
        assert_eq!(w.doc_origin, ORIGIN);
        w.event(&requested("f5-vpn-test://vpn.test/?x=1", "MAIN"), true);
        assert!(!w.links.back().unwrap().main, "from a frame target, whatever its frame id says");
        w.event(&requested("f5-epi://x/", "MAIN"), false);
        w.event(&requested("f5-epi://x/other", "MAIN"), false);
        w.event(&ev("Browser.downloadWillBegin", Json::Obj(vec![])), false);
        w.event(&child_navigated("C1", "https://other.test"), false);
        let c = w.counts();
        assert_eq!((c.links_from_frames, c.other_schemes, c.downloads, c.cross_site_frames_portal, c.cross_site_frames_signin, c.links_before_button_1), (1, 1, 1, 1, 0, 0), "{c:?}");
    }

    /// Review 6b.1: the helper's own about:blank is the commit whose loader id its own `Page.navigate` returned; any other about:blank commit
    /// (the page's own) is a fault once armed; and a document with no origin reads as "null", as `location.origin` does, so the page is not "lost".
    #[test]
    fn only_the_commit_of_the_helpers_own_navigation_is_excused() {
        let mut w = Watch::new(&["f5-vpn-test"]);
        w.know_origins(ORIGIN, &[ORIGIN.to_string()]);
        w.event(&navigated(ORIGIN), false);
        w.arm();
        w.own_loader("OWN-1");
        w.event(&blank_commit("OWN-1"), false);
        assert_eq!(w.fault, None, "the helper's own about:blank");
        assert_eq!(w.doc_origin, "null");
        w.event(&blank_commit("PAGE-2"), false);
        assert_eq!(w.fault, Some(FAULT_COMMIT), "the page's own about:blank, shortly after");
        // the same commit repeated with the own loader id is still excused (the helper sends it more than once, one answer each)
        let mut w = Watch::new(&["f5-vpn-test"]);
        w.know_origins(ORIGIN, &[ORIGIN.to_string()]);
        w.arm();
        w.own_loader("OWN-A");
        w.own_loader("OWN-B");
        w.event(&blank_commit("OWN-B"), false);
        w.event(&blank_commit("OWN-A"), false);
        assert_eq!(w.fault, None);
    }

    /// Review 5, item 1: a window a page opens (window.open with a user's click) shows Chrome's own dialog in that window, and no event names the
    /// link; so the reader thread closes any page target but the one tab, whatever its address (measured in real Chrome 159: the dialog stayed up).
    #[test]
    fn the_reader_closes_every_page_target_but_the_one_tab() {
        let text = |c: Option<(Vec<u8>, bool)>| c.map(|b| String::from_utf8(b.0).unwrap());
        let popup = text(cancel_call(&target("POP", "page", ""), "S1", "MAIN", 7)).expect("a window with no address is closed");
        assert!(popup.contains("Target.closeTarget") && popup.contains("\"POP\"") && !popup.contains("sessionId"), "{popup}");
        assert!(text(cancel_call(&target("MAIN", "page", "https://x.test/"), "S1", "MAIN", 7)).is_none(), "the one tab is never closed");
        assert!(text(cancel_call(&target("MAIN", "page", "f5-vpn-test://a/"), "S1", "MAIN", 7)).is_none(), "nor the one tab with the link as its address");
        assert!(text(cancel_call(&target("W", "service_worker", "https://x.test/sw.js"), "S1", "MAIN", 7)).is_none(), "only pages");
        assert!(text(cancel_call(&target("POP", "page", ""), "S1", "", 7)).is_none(), "no tab known yet: nothing is closed");
    }

    /// Fault 2: a link from another frame, or while the main frame is on another origin, is not taken.
    #[test]
    fn a_link_from_an_iframe_or_another_origin_is_not_taken() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.nav_frame = "CHILD".into();
        let (mut b, asked, _, _) = rig(p);
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None, "a child frame's link");
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));

    }

    /// Fault 2: a press on another origin does nothing, checked inside the script itself.
    #[test]
    fn a_press_on_another_origin_does_nothing() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.origin = "https://evil.test".into();
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.main_origin().unwrap(), "https://evil.test");
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::NotThere);
        assert!(!b.button_visible("Tunnel", ORIGIN).unwrap());
        let js = format!("{} && ", origin_is(ORIGIN));
        assert!(js.contains(r#"location.origin === "https://portal.test""#));
    }

    /// Fault 3: scripts run in an isolated world, and a page's exception text is never repeated.
    #[test]
    fn scripts_run_isolated_and_page_text_is_not_repeated() {
        let (mut b, asked, _, page) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        {
            let asked = asked.lock().unwrap();
            assert!(asked.iter().any(|a| a.starts_with("Page.createIsolatedWorld") && a.contains("\"grantUniveralAccess\":false")));
            let evals: Vec<&String> = asked.iter().filter(|a| a.starts_with("Runtime.evaluate")).collect();
            assert!(!evals.is_empty() && evals.iter().all(|a| a.contains("\"contextId\":7")), "every script names the isolated world: {evals:?}");
        }
        page.lock().unwrap().exception = Some("PAGETEXT document.cookie=COOKIESECRET f5-vpn://h/?token=LINKSECRET".into());
        for e in [b.button_visible("Tunnel", ORIGIN).unwrap_err(), b.press("Tunnel", ORIGIN).unwrap_err(), b.password_visible().unwrap_err()] {
            assert!(!e.contains("PAGETEXT") && !e.contains("COOKIESECRET") && !e.contains("LINKSECRET"), "{e}");
            assert!(e.len() < 100);
        }
    }

    #[test]
    fn the_scripts_see_fixed_and_shadow_password_fields() {
        // the script text: position:fixed has no offsetParent, so visibility is by client rects and style, and open shadow roots are walked
        assert!(PRELUDE.contains("getClientRects().length > 0") && PRELUDE.contains("shadowRoot"));
        assert!(!PRELUDE.contains("offsetParent"));
        assert!(!find_button("x").contains("offsetParent"));
    }

    /// Fault 5: a flood of events does not grow the queue or kill the pipe; a lone surrogate in an event is dropped, not fatal.
    #[test]
    fn an_event_flood_is_dropped_and_the_pipe_survives() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.flood = 20;
        let (mut b, _, _, _) = rig(p);
        for _ in 0..5 {
            assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        }
        assert!(b.cdp.watch.links.len() <= MAX_LINKS, "{} links kept", b.cdp.watch.links.len());
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert!(poll_link(&mut b).is_some(), "the link still arrives through the flood");
    }

    #[test]
    fn a_navigation_to_another_scheme_is_not_the_handoff() {
        let mut p = FakePage::new(false, &["A"]);
        p.nav_url = "https://example.invalid/".into();
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.press("A", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None);
    }

    /// Fault 7: a certificate error on any load is seen.
    #[test]
    fn a_certificate_error_is_seen() {
        let (mut b, _, _, _) = rig(FakePage::new(false, &[]));
        assert!(!b.security_fault().unwrap());
        b.cdp.watch.event(&json::parse(r#"{"method":"Network.loadingFailed","params":{"errorText":"net::ERR_CERT_AUTHORITY_INVALID"}}"#).unwrap(), false);
        assert!(b.security_fault().unwrap());
    }

    #[test]
    fn the_button_text_is_quoted_into_the_script() {
        let js = find_button("a\"b'c</script>");
        assert!(js.contains(r#"=== "a\"b'c</script>""#), "{js}");
    }

    #[test]
    fn only_chromes_own_net_error_codes_are_repeated() {
        assert_eq!(net_error("net::ERR_NAME_NOT_RESOLVED"), Some("net::ERR_NAME_NOT_RESOLVED"));
        assert_eq!(net_error("net::ERR_x <script>"), None);
        assert_eq!(net_error("secret"), None);
    }

    /// Fault 5: a Chrome that does not answer Browser.close, or does not end, is ended by its handle.
    #[test]
    fn a_chrome_that_does_not_end_is_ended_by_its_handle() {
        let (mut b, _, alive, _) = rig(FakePage::new(false, &[]));
        b.close_wait = Duration::from_millis(300);
        b.proc.1 = true; // ignores Browser.close
        let e = b.close().unwrap_err();
        assert!(e.contains("4242"), "{e}");
        assert!(!b.proc.1 && !*alive.lock().unwrap(), "terminate ended it by its handle");
    }

    #[test]
    fn a_close_that_gets_no_answer_still_ends_chrome() {
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.close_wait = Duration::from_millis(300);
        b.proc.1 = true;
        let e = b.close().unwrap_err();
        assert!(e.contains("no answer from Chrome"), "{e}");
        assert!(!b.proc.1 && !*alive.lock().unwrap());
    }

    // ---- spec_vpn_fix2.md ----

    const LINK: &str = "f5-vpn-test://vpn.test/?server=vpn.test";

    fn ev(method: &str, params: Json) -> Json {
        Json::Obj(vec![("method".into(), Json::str(method)), ("params".into(), params), ("sessionId".into(), Json::str("S1"))])
    }

    fn navigated(origin: &str) -> Json {
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str(origin)), ("url".into(), Json::str("https://x.test/"))]))]))
    }

    fn requested(url: &str, frame: &str) -> Json {
        ev("Page.frameRequestedNavigation", Json::Obj(vec![("url".into(), Json::str(url)), ("frameId".into(), Json::str(frame)), ("reason".into(), Json::str("scriptInitiated"))]))
    }

    fn request_sent(url: &str, frame: &str) -> Json {
        ev("Network.requestWillBeSent", Json::Obj(vec![("requestId".into(), Json::str("R1")), ("frameId".into(), Json::str(frame)), ("request".into(), Json::Obj(vec![("url".into(), Json::str(url))])), ("redirectResponse".into(), Json::Obj(vec![("status".into(), Json::int(302))]))]))
    }

    fn target(id: &str, kind: &str, url: &str) -> Json {
        Json::Obj(vec![
            ("method".into(), Json::str("Target.targetCreated")),
            ("params".into(), Json::Obj(vec![("targetInfo".into(), Json::Obj(vec![("targetId".into(), Json::str(id)), ("type".into(), Json::str(kind)), ("url".into(), Json::str(url))]))])),
        ])
    }

    fn navigated_url(origin: &str, url: &str) -> Json {
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str(origin)), ("url".into(), Json::str(url))]))]))
    }

    fn child_navigated(id: &str, origin: &str) -> Json {
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str(id)), ("parentId".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str(origin)), ("url".into(), Json::str("about:blank"))]))]))
    }

    fn detached(id: &str) -> Json {
        ev("Page.frameDetached", Json::Obj(vec![("frameId".into(), Json::str(id)), ("reason".into(), Json::str("remove"))]))
    }

    /// A main-frame document request; `prev` is the address it was redirected from.
    fn doc_request(id: &str, url: &str, prev: Option<&str>) -> Json {
        let mut p = vec![("requestId".into(), Json::str(id)), ("frameId".into(), Json::str("MAIN")), ("type".into(), Json::str("Document")), ("request".into(), Json::Obj(vec![("url".into(), Json::str(url))]))];
        if let Some(prev) = prev {
            p.push(("redirectResponse".into(), Json::Obj(vec![("url".into(), Json::str(prev)), ("status".into(), Json::int(302))])));
        }
        ev("Network.requestWillBeSent", Json::Obj(p))
    }

    fn window(id: &str, url: &str, opener: &str) -> Json {
        Json::Obj(vec![
            ("method".into(), Json::str("Target.targetCreated")),
            ("params".into(), Json::Obj(vec![("targetInfo".into(), Json::Obj(vec![("targetId".into(), Json::str(id)), ("type".into(), Json::str("page")), ("url".into(), Json::str(url)), ("openerFrameId".into(), Json::str(opener))]))])),
        ])
    }

    /// A rig whose button press makes Chrome send exactly these events.
    fn rig_with(events: Vec<Json>) -> Rig {
        let mut p = FakePage::new(false, &["Start"]);
        p.press_events = events;
        rig(p)
    }

    const SIGNIN: &str = "https://signin.test";

    /// A rig that knows the portal and one sign-in origin and has been told that button 1 is pressed.
    fn guarded(events: Vec<Json>) -> Rig {
        let mut r = rig_with(events);
        r.0.know_origins(ORIGIN, &[ORIGIN.to_string(), SIGNIN.to_string()]).unwrap();
        r.0.guard_navigation().unwrap();
        r
    }

    fn after_press(b: &mut CdpBrowser<FakeProc>) {
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
    }

    /// Rule 1 (4): from button 1 the main frame commits only the portal's and the sign-in origins, judged from the ordered events.
    #[test]
    fn a_commit_off_the_portal_and_the_sign_in_origins_is_a_fault_as_soon_as_it_is_read() {
        // ok: the sign-in origin and back
        let (mut b, _, _, _) = guarded(vec![navigated_url(SIGNIN, "https://signin.test/login"), navigated_url(ORIGIN, "https://portal.test/x")]);
        after_press(&mut b);
        assert_eq!(b.stray().unwrap(), None);
        // a quick round trip through another origin leaves the fault, though the page is back on the portal
        let (mut b, _, _, _) = guarded(vec![navigated_url("https://evil.test", "https://evil.test/"), navigated_url(ORIGIN, "https://portal.test/")]);
        after_press(&mut b);
        assert_eq!(b.stray().unwrap().as_deref(), Some(FAULT_COMMIT));
        assert_eq!(b.main_origin().unwrap(), ORIGIN);
        // about:blank (an opaque origin), blob: and data: documents, even with the portal's own origin
        for (origin, url) in [("://", "about:blank"), (ORIGIN, "blob:https://portal.test/6f1c"), (ORIGIN, "data:text/html,x"), ("https://portal.test:8443", "https://portal.test:8443/")] {
            let (mut b, _, _, _) = guarded(vec![navigated_url(origin, url)]);
            after_press(&mut b);
            assert_eq!(b.stray().unwrap().as_deref(), Some(FAULT_COMMIT), "{url}");
        }
        // before button 1 nothing is judged; the first fault stays
        let (mut b, _, _, _) = rig_with(vec![navigated_url("https://evil.test", "https://evil.test/")]);
        b.know_origins(ORIGIN, &[ORIGIN.to_string()]).unwrap();
        after_press(&mut b);
        assert_eq!(b.stray().unwrap(), None);
        let (mut b, _, _, _) = guarded(vec![navigated_url("https://evil.test", "https://evil.test/"), window("P1", LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.stray().unwrap().as_deref(), Some(FAULT_COMMIT));
        assert_eq!(b.stray().unwrap().as_deref(), Some(FAULT_COMMIT), "the first fault stays");
        // the helper's own about:blank after taking the link is not a fault
        let (mut b, _, _, _) = guarded(vec![requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert!(b.handoff_url(ORIGIN).unwrap().is_some());
        assert_eq!(b.stray().unwrap(), None);
    }

    /// Rule 1 (4): a redirect chain toward the link with any hop off the portal is refused.
    #[test]
    fn a_redirect_chain_with_a_hop_off_the_portal_is_refused() {
        let (p, e) = ("https://portal.test/a", "https://evil.test/hop");
        let chain = |hops: Vec<Json>| {
            let (mut b, _, _, _) = guarded(hops);
            after_press(&mut b);
            b.handoff_url(ORIGIN)
        };
        // portal, portal, link
        assert_eq!(chain(vec![doc_request("R1", p, None), doc_request("R1", LINK, Some(p))]).unwrap().map(|c| c.url).as_deref(), Some(LINK));
        // portal, evil, link
        assert_eq!(chain(vec![doc_request("R1", p, None), doc_request("R1", e, Some(p)), doc_request("R1", LINK, Some(e))]).unwrap_err(), FAULT_CHAIN);
        // evil, portal, link (the first hop is off the portal)
        assert_eq!(chain(vec![doc_request("R1", e, None), doc_request("R1", p, Some(e)), doc_request("R1", LINK, Some(p))]).unwrap_err(), FAULT_CHAIN);
        // portal, evil, portal, link: back on the portal at the end, still refused
        assert_eq!(chain(vec![doc_request("R1", p, None), doc_request("R1", e, Some(p)), doc_request("R1", p, Some(e)), doc_request("R1", LINK, Some(p))]).unwrap_err(), FAULT_CHAIN);
        // another request's chain does not count against this one
        assert!(chain(vec![doc_request("R9", e, None), doc_request("R1", p, None), doc_request("R1", LINK, Some(p))]).unwrap().is_some());
        // a default port is the same origin
        assert!(chain(vec![doc_request("R1", "https://PORTAL.test:443/a", None), doc_request("R1", LINK, Some("https://portal.test/a"))]).unwrap().is_some());
        assert_eq!(origin_of("http://User@Host.test:80/x?y#z"), "http://host.test");
        assert_eq!(origin_of("https://h.test:8443"), "https://h.test:8443");
    }

    /// Rule 1: exactly one link is accepted; a different one before, with or after it fails the run. The same link twice is one.
    #[test]
    fn a_second_different_link_fails_the_run_and_the_same_link_twice_is_one() {
        let other = "f5-vpn-test://vpn.test/?server=vpn.test&session=OTHER";
        let (mut b, _, _, _) = guarded(vec![requested(LINK, "MAIN"), request_sent(LINK, "MAIN")]);
        after_press(&mut b);
        assert!(b.handoff_url(ORIGIN).unwrap().is_some());
        let (mut b, _, _, _) = guarded(vec![requested(LINK, "MAIN"), requested(other, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_MULTI);
        // a flood: 1 ms apart, 2000 different links
        let flood: Vec<Json> = (0..2000).map(|i| requested(&format!("f5-vpn-test://vpn.test/?server=vpn.test&session=F{i}"), "MAIN")).collect();
        let (mut b, asked, _, _) = guarded(flood);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_MULTI);
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")), "none of the flood was taken");
        // a different link that arrives after the first was taken (while Chrome is told to leave it)
        let mut p = FakePage::new(false, &["Start"]);
        p.press_events = vec![requested(LINK, "MAIN")];
        p.navigate_events = vec![requested(other, "MAIN")];
        let (mut b, _, _, _) = rig(p);
        b.know_origins(ORIGIN, &[ORIGIN.to_string()]).unwrap();
        b.guard_navigation().unwrap();
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_MULTI);
    }

    /// Review 4, 4b.3 and review 5b.5: an event that can carry a main-frame navigation, a document redirect or a window opened with the
    /// link, and is too large to read, fails the run with a fixed text. A large event of a rule kind that cannot (a 300 KB POST of a
    /// script's, a frame going away) is dropped and counted. One no rule uses is dropped unread.
    #[test]
    fn a_navigation_event_too_large_to_read_fails_the_run_and_other_big_events_are_dropped_and_counted() {
        let run = |msg: String| -> (Option<String>, u32) {
            let mut bytes = msg.into_bytes();
            bytes.push(0);
            let mut cdp = Cdp::new(std::io::Cursor::new(bytes), std::io::sink(), &["f5-vpn-test"]);
            let t = Instant::now();
            loop {
                if let Err(e) = cdp.pump() {
                    return (Some(e), cdp.dropped());
                }
                assert!(t.elapsed() < Duration::from_secs(5), "no end");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let pad = "A".repeat(MAX_EVENT + 10);
        let plain = |m: &str| format!(r#"{{"method":"{m}","params":{{"x":"{pad}"}}}}"#);
        for m in ["Page.frameRequestedNavigation", "Target.targetCreated", "Target.targetInfoChanged"] {
            assert_eq!(run(plain(m)).0.as_deref(), Some(EVENT_TOO_BIG), "{m}");
        }
        // a request: a document (a redirect chain) or one naming the link fails; a script's POST does not
        let req = |kind: &str, url: &str| format!(r#"{{"method":"Network.requestWillBeSent","params":{{"requestId":"1","request":{{"url":"{url}","method":"POST","postData":"{pad}"}},"type":"{kind}","frameId":"MAIN"}}}}"#);
        assert_eq!(run(req("Document", "https://portal.test/x")).0.as_deref(), Some(EVENT_TOO_BIG));
        assert_eq!(run(req("XHR", "f5-vpn-test://h/?x")).0.as_deref(), Some(EVENT_TOO_BIG));
        let (e, dropped) = run(req("XHR", "https://portal.test/api"));
        assert_eq!((e.as_deref(), dropped), (Some("Chrome closed the pipe"), 1), "a 300 KB POST of a script's is dropped and counted");
        for m in ["Page.frameDetached", "Target.targetDestroyed"] {
            assert_eq!(run(plain(m)), (Some("Chrome closed the pipe".into()), 1), "{m}");
        }
        assert_eq!(run(plain("Network.dataReceived")), (Some("Chrome closed the pipe".into()), 0), "an event no rule reads is dropped, not counted");
    }

    /// Review 5b.5: an event of a rule kind that cannot be read at all fails the run; it is never dropped silently. A lone surrogate in a
    /// page's text is not unreadable: it is replaced.
    #[test]
    fn an_unreadable_rule_event_fails_the_run_and_a_lone_surrogate_does_not() {
        let first = |raw: Vec<u8>| {
            let mut bytes = raw;
            bytes.push(0);
            let mut cdp = Cdp::new(std::io::Cursor::new(bytes), std::io::sink(), &["f5-vpn-test"]);
            let t = Instant::now();
            loop {
                if let Err(e) = cdp.pump() {
                    return (e, cdp.watch.doc_origin.clone());
                }
                assert!(t.elapsed() < Duration::from_secs(5), "no end");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        for m in RULE_EVENTS {
            // the scheme's name is in it, so it is an event the rules read
            let mut raw = format!(r#"{{"method":"{m}","params":{{"x":"f5-vpn-test:"#).into_bytes();
            raw.extend_from_slice(&[0xff, 0xfe]);
            raw.extend_from_slice(br#""}}"#);
            assert_eq!(first(raw).0, EVENT_UNREADABLE, "{m}");
        }
        // not a rule kind: dropped
        let mut raw = br#"{"method":"Network.dataReceived","params":{"x":""#.to_vec();
        raw.extend_from_slice(&[0xff]);
        raw.extend_from_slice(br#""}}"#);
        assert_eq!(first(raw).0, "Chrome closed the pipe");
        // a frame name with a lone surrogate: the navigation is read, the origin is taken, the run goes on
        let raw = br#"{"method":"Page.frameNavigated","params":{"frame":{"id":"M","name":"\ud800","securityOrigin":"https://portal.test","url":"https://portal.test/"}}}"#.to_vec();
        assert_eq!(first(raw), ("Chrome closed the pipe".into(), "https://portal.test".into()));
    }

    /// Rule 2: a frame Chrome keeps in another process shows only as an `iframe` target, not in the frame tree.
    #[test]
    fn a_frame_in_another_process_is_a_foreign_frame_until_its_target_goes() {
        let iframe = |id: &str| target(id, "iframe", "");
        let destroyed = |id: &str| Json::Obj(vec![("method".into(), Json::str("Target.targetDestroyed")), ("params".into(), Json::Obj(vec![("targetId".into(), Json::str(id))]))]);
        let (mut b, _, _, _) = guarded(vec![iframe("O1"), requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        // review 4 (4b.2): it stays a fault after the target goes, until the next main-frame commit
        let (mut b, _, _, _) = guarded(vec![iframe("O1"), destroyed("O1"), requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        // an iframe target is not a second window
        assert_eq!(b.stray().unwrap(), None);
    }

    /// Review 5b.1: a frame of another site that outlives the commit to a clean page (it still runs in `pagehide`) may still send the top
    /// frame to the link; it is a foreign frame until its own target is destroyed, not until the next commit.
    #[test]
    fn a_frame_that_outlives_the_commit_is_foreign_until_its_target_goes() {
        let iframe = |id: &str| target(id, "iframe", "");
        let destroyed = |id: &str| Json::Obj(vec![("method".into(), Json::str("Target.targetDestroyed")), ("params".into(), Json::Obj(vec![("targetId".into(), Json::str(id))]))]);
        // from the portal, and from a sign-in page: the page leaves for a clean portal page while the frame still runs
        for before in [vec![], vec![navigated_url(SIGNIN, "https://signin.test/login")]] {
            let mut ev: Vec<Json> = before.clone();
            ev.extend([iframe("O1"), navigated_url(ORIGIN, "https://portal.test/x"), requested(LINK, "MAIN")]);
            let (mut b, _, _, _) = guarded(ev);
            after_press(&mut b);
            assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN, "the frame still ran at the commit");
            // the link as a redirect of the clean page's own request
            let mut ev: Vec<Json> = before.clone();
            ev.extend([iframe("O1"), navigated_url(ORIGIN, "https://portal.test/x"), request_sent(LINK, "MAIN")]);
            let (mut b, _, _, _) = guarded(ev);
            after_press(&mut b);
            assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
            // a clean portal after the framed page, once the frame's target is gone: handed over
            let mut ev: Vec<Json> = before;
            ev.extend([iframe("O1"), navigated_url(ORIGIN, "https://portal.test/x"), destroyed("O1"), requested(LINK, "MAIN")]);
            let (mut b, _, _, _) = guarded(ev);
            after_press(&mut b);
            assert!(b.handoff_url(ORIGIN).unwrap().is_some(), "a clean portal after a framed sign-in page still hands over");
        }
    }

    /// Rule 2: no frame from another origin may be in the portal page when the link comes (from the events, and from the frame tree).
    #[test]
    fn a_link_with_a_frame_from_another_origin_in_the_page_is_refused() {
        // an iframe from another origin, then the link by the main frame
        let (mut b, _, _, _) = guarded(vec![child_navigated("C1", "https://evil.test"), requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        // the frame has gone by the time the link comes, or has moved to the portal: still refused (4b.2: the flag is per document)
        let (mut b, _, _, _) = guarded(vec![child_navigated("C1", "https://evil.test"), detached("C1"), requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        let (mut b, _, _, _) = guarded(vec![child_navigated("C1", "https://evil.test"), child_navigated("C1", ORIGIN), requested(LINK, "MAIN")]);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        // a child from the portal's own origin (a frame of about:blank, srcdoc) is fine; 3000 of them cost nothing
        let kids: Vec<Json> = (0..3000).map(|i| child_navigated(&format!("K{i}"), ORIGIN)).chain([requested(LINK, "MAIN")]).collect();
        let (mut b, _, _, _) = guarded(kids);
        after_press(&mut b);
        assert!(b.handoff_url(ORIGIN).unwrap().is_some());
        // a frame the events did not show but the tree does
        let mut p = FakePage::new(false, &["Start"]);
        p.press_events = vec![requested(LINK, "MAIN")];
        p.child_origins = vec![ORIGIN.to_string(), "https://evil.test".to_string()];
        let (mut b, asked, _, _) = rig(p);
        after_press(&mut b);
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_FOREIGN);
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));
        // a flood of foreign frames is a fault, not a growing list
        let kids: Vec<Json> = (0..200).map(|i| child_navigated(&format!("K{i}"), "https://evil.test")).collect();
        let (mut b, _, _, _) = guarded(kids);
        after_press(&mut b);
        assert_eq!(b.stray().unwrap().as_deref(), Some(FAULT_FRAMES));
    }


    fn press_and_poll(b: &mut CdpBrowser<FakeProc>) -> Option<String> {
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        b.handoff_url(ORIGIN).unwrap().map(|c| c.url)
    }

    /// Fault 1 (review 2): the page goes to another origin, asks for the link there, and is back on the portal within 20 ms. The poll
    /// then finds the portal, but the link was asked for by the other origin's document and is refused.
    #[test]
    fn a_link_asked_for_on_another_origin_in_a_quick_round_trip_is_refused() {
        let (mut b, asked, _, _) = rig_with(vec![navigated("https://evil.test"), requested(LINK, "MAIN"), navigated(ORIGIN)]);
        assert_eq!(b.main_origin().unwrap(), ORIGIN, "the poll sees the portal again");
        assert_eq!(press_and_poll(&mut b), None, "the link came from the other origin's document");
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));
        // the same events without the round trip: taken
        let (mut b, _, _, _) = rig_with(vec![navigated(ORIGIN), requested(LINK, "MAIN")]);
        assert_eq!(press_and_poll(&mut b).as_deref(), Some(LINK));
    }

    /// Fault 9: a link that arrives as a redirect of the main frame's request is judged by the same rules.
    #[test]
    fn a_link_by_redirect_is_taken_from_the_portal_and_refused_from_another_origin() {
        let (mut b, _, _, _) = rig_with(vec![request_sent(LINK, "MAIN")]);
        assert_eq!(press_and_poll(&mut b).as_deref(), Some(LINK));
        let (mut b, _, _, _) = rig_with(vec![navigated("https://evil.test"), request_sent(LINK, "MAIN"), navigated(ORIGIN)]);
        assert_eq!(press_and_poll(&mut b), None);
        let (mut b, _, _, _) = rig_with(vec![request_sent(LINK, "CHILD")]);
        assert_eq!(press_and_poll(&mut b), None, "a request of a child frame");
    }

    /// Review 3, rule 1: any window or tab but the one is a fault at once, whatever it holds and whoever opened it; it is closed.
    #[test]
    fn any_second_page_target_fails_the_run_and_is_closed() {
        for (i, ev) in [window("P1", LINK, "MAIN"), window("P2", "about:blank", "MAIN"), window("P3", "https://portal.test/x", "CHILD"), window("P4", LINK, "NOBODY")].into_iter().enumerate() {
            let (mut b, asked, _, _) = rig_with(vec![ev]);
            assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
            let t = Instant::now();
            let why = loop {
                if let Some(w) = b.stray().unwrap() {
                    break w;
                }
                assert!(t.elapsed() < Duration::from_secs(5), "no fault for case {i}");
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(why, FAULT_TARGET);
            assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_TARGET, "no link is taken once a second target has been opened");
            assert!(asked.lock().unwrap().iter().any(|a| a.starts_with("Target.closeTarget") && a.contains(&format!("P{}", i + 1))), "closed");
            assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")), "nothing was taken");
        }
        // a target of another type (a worker, say) is not a window
        let (mut b, _, _, _) = rig_with(vec![target("W1", "service_worker", "https://portal.test/sw.js")]);
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(b.stray().unwrap(), None);
    }

    /// Fault 1: a main-frame navigation that cannot be read, or is huge, is never skipped (a stale origin would let a link through).
    #[test]
    fn a_navigation_event_is_never_dropped_unread() {
        let (to_chrome, _chrome_in) = std::sync::mpsc::channel::<Vec<u8>>();
        let (from_chrome, chrome_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut cdp = Cdp::new(PipeR(chrome_out, Vec::new()), PipeW(to_chrome), &["f5-vpn-test"]);
        // 300 KB URL, over the size an ordinary event may have: still read
        let big = format!("{{\"method\":\"Page.frameNavigated\",\"params\":{{\"frame\":{{\"id\":\"M\",\"securityOrigin\":\"https://evil.test\",\"url\":\"https://evil.test/{}\"}}}}}}", "A".repeat(300_000));
        let mut raw = big.into_bytes();
        raw.push(0);
        from_chrome.send(raw).unwrap();
        let t = Instant::now();
        while cdp.watch.doc_origin != "https://evil.test" {
            cdp.pump().unwrap();
            assert!(t.elapsed() < Duration::from_secs(5), "the large navigation was not read");
            std::thread::sleep(Duration::from_millis(10));
        }
        // one that cannot be read (not UTF-8): the run ends, it is not skipped
        let mut raw = br#"{"method":"Page.frameNavigated","params":{"frame":{"id":"M","securityOrigin":"#.to_vec();
        raw.extend_from_slice(&[b'"', 0xff, b'"', b'}', b'}', b'}']);
        raw.push(0);
        from_chrome.send(raw).unwrap();
        let t = Instant::now();
        let e = loop {
            if let Err(e) = cdp.pump() {
                break e;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "an unreadable navigation was skipped");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!e.is_empty());
    }

    /// Review 3: `close` keeps within the run's end plus the stated grace (`CLOSE_GRACE`): the unanswered ask and the wait for the process
    /// together, not each.
    #[test]
    fn close_keeps_within_the_runs_end_plus_the_grace() {
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.deadline = Instant::now() - Duration::from_secs(1); // the run's time is used up
        let t = Instant::now();
        let e = b.close().unwrap_err();
        let took = t.elapsed();
        assert!(e.contains("did not close") && !*alive.lock().unwrap(), "{e}");
        assert!(took < CLOSE_GRACE + Duration::from_millis(700), "{took:?} is more than the grace {CLOSE_GRACE:?}");
        assert!(took >= CLOSE_GRACE - Duration::from_millis(200), "{took:?}");
    }

    /// Fault 3: a page that changed under a script is counted and looked at again, never an error and never a blind repeat.
    #[test]
    fn a_page_that_changed_under_a_script_is_counted_not_failed() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.lose_evals = 1;
        let (mut b, _, _, page) = rig(p);
        assert!(!b.button_visible("Tunnel", ORIGIN).unwrap(), "a lost look is `not seen now`");
        assert_eq!(b.lost_contexts(), 1);
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap(), "looked at again");
        page.lock().unwrap().lose_evals = 1;
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Lost);
        assert_eq!(b.lost_contexts(), 2);
        // an error that is not a lost context is still an error
        page.lock().unwrap().exception = Some("x".into());
        assert!(b.password_visible().is_err());
        assert_eq!(b.lost_contexts(), 2);
    }

    #[test]
    fn only_chromes_32000_or_a_gone_context_is_a_lost_context() {
        assert!(is_lost(&format!("Runtime.evaluate: Chrome answered with error code -32000{LOST}")));
        assert!(!is_lost("Runtime.evaluate: Chrome answered with error code -32601"));
        assert!(!is_lost("Runtime.evaluate: the page check could not run"));
    }

    /// Fault 5: the password detector's script.
    #[test]
    fn the_password_detector_takes_any_case_current_password_and_same_origin_iframes() {
        assert!(PASSWORD_SCRIPT.contains("[type=\"password\" i]"), "{PASSWORD_SCRIPT}");
        assert!(PASSWORD_SCRIPT.contains("autocomplete~=\"current-password\" i"));
        assert!(PASSWORD_SCRIPT.contains("document, true"), "iframes are searched");
        assert!(PRELUDE.contains("contentDocument") && PRELUDE.contains("localName === 'iframe'"));
        assert!(!find_button("x").contains("true)"), "buttons are not looked for in iframes");
    }

    /// Fault 4: a page that takes longer than one call's 10 s still loads: the navigation gets what is left of the run.
    #[test]
    fn a_slow_page_gets_the_runs_remaining_time_not_one_calls() {
        let mut p = FakePage::new(false, &[]);
        p.navigate_delay = Duration::from_millis(600);
        let (mut b, _, _, _) = rig(p);
        b.call_wait = Duration::from_millis(150); // the stand-in for 10 s
        b.navigate("https://x.test/").unwrap();
        // a plain call still has only its own wait
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, _, _) = rig(p);
        b.call_wait = Duration::from_millis(150);
        let e = b.cdp.call_within("Browser.close", Json::Obj(vec![]), None, b.call_wait).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
    }

    /// Fault 7: no call waits past the end of the run, and a close gets only a short grace then.
    #[test]
    fn nothing_waits_past_the_end_of_the_run() {
        let mut p = FakePage::new(false, &[]);
        p.navigate_delay = Duration::from_secs(3);
        let (mut b, _, _, _) = rig(p);
        b.deadline = Instant::now() + Duration::from_millis(300);
        let t = Instant::now();
        let e = b.navigate("https://x.test/").unwrap_err();
        assert!(e.contains("no answer") && t.elapsed() < Duration::from_secs(2), "{e} after {:?}", t.elapsed());
        b.deadline = Instant::now() - Duration::from_secs(1);
        assert!(b.main_origin().unwrap_err().contains("whole run took longer"));
        assert!(b.navigate("https://x.test/").unwrap_err().contains("whole run took longer"));
        // a close after the end: the grace only, then the process is ended by its handle
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.proc.1 = true;
        b.deadline = Instant::now() - Duration::from_secs(1);
        let t = Instant::now();
        assert!(b.close().is_err());
        assert!(t.elapsed() >= CLOSE_GRACE && t.elapsed() < CLOSE_WAIT, "{:?}", t.elapsed());
        assert!(!*alive.lock().unwrap() && !b.proc.1);
    }

    /// Fault 7: the browser is launched with the run's remaining time as its deadline.
    #[test]
    fn connect_takes_the_runs_remaining_time_as_the_deadline() {
        let (b, _, _, _) = rig(FakePage::new(false, &[]));
        let left = b.deadline.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(290) && left <= Duration::from_secs(300), "{left:?}");
    }

    /// spec_vpn_inspect.md: how the link arrived is kept (`direct`, `redirect`, `new_target`).
    #[test]
    fn how_the_link_arrived_is_told() {
        for (events, how) in [(vec![requested(LINK, "MAIN")], Arrival::Direct), (vec![request_sent(LINK, "MAIN")], Arrival::Redirect)] {
            let (mut b, _, _, _) = rig_with(events);
            assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
            std::thread::sleep(Duration::from_millis(150));
            let c = b.handoff_url(ORIGIN).unwrap().expect("a link");
            assert_eq!(c.how, how);
            assert!(!format!("{c:?}").contains("vpn.test"), "Debug shows no text of the link");
        }
        // a link in a new window is no longer taken (review 3): the window is a fault
        let (mut b, _, _, _) = rig_with(vec![window("P1", LINK, "MAIN")]);
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(b.handoff_url(ORIGIN).unwrap_err(), FAULT_TARGET);
    }
}
