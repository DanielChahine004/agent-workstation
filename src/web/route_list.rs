//! The list of what `job serve` serves, for the phone connector's view registry and the voice `act` tool (`GET /api/routes`).
//! The router (`routes.rs` and the modules it hands paths to) does not read this table; `tests/routes_list.rs` fails when
//! the router and the table differ.

use serde_json::{json, Value};

/// One key of a POST body: name, JSON type, whether the route refuses a body without it.
pub type Key = (&'static str, &'static str, bool);

pub struct Route {
    pub method: &'static str,
    /// A pattern; `<name>` stands for one path segment.
    pub path: &'static str,
    /// `view` (JSON or text read), `action` (changes something), `asset` (a file), `page` (the dashboard page).
    pub kind: &'static str,
    /// `weighty`: a voice action that changes or stops work, starts an install or deletes; `light` otherwise; `never`: not a voice
    /// action at all (hook and connector plumbing, not buttons). Weights follow the user's choices of 18 Dec 2026 recorded in the voice
    /// plan (voice_acts_plan.md, Choices): buttons that change voice's own power are open to voice, as weighty acts; stop is weighty since 26 Dec 2026 (the user's choice: a light act has no read-back, and a stop cannot be undone).
    /// What the app does on a tap, voice does on a read-back and the user's spoken yes (the user, 25 Dec 2026): see [`weight`] and
    /// [`waits_for_tap`] for what the config key `voice_acts_need_tap` and the sign-in routes change.
    pub weight: &'static str,
    pub purpose: &'static str,
    pub body: &'static [Key],
    /// The query keys the route reads (a POST that takes none lists none; `voice_act` refuses any other key).
    pub query: &'static [&'static str],
    /// A concrete path the route serves (the test drives it).
    pub example: &'static str,
    /// The body the test sends with `example`; a POST that would act is probed with a body its route refuses at once.
    pub probe: &'static str,
}

const fn g(path: &'static str, kind: &'static str, purpose: &'static str, example: &'static str) -> Route {
    Route { method: "GET", path, kind, weight: "light", purpose, body: &[], query: &[], example, probe: "" }
}
const fn p(path: &'static str, weight: &'static str, purpose: &'static str, body: &'static [Key], example: &'static str, probe: &'static str) -> Route {
    Route { method: "POST", path, kind: "action", weight, purpose, body, query: &[], example, probe }
}

const fn pq(path: &'static str, weight: &'static str, purpose: &'static str, query: &'static [&'static str], example: &'static str) -> Route {
    Route { method: "POST", path, kind: "action", weight, purpose, body: &[], query, example, probe: "" }
}
const fn gq(path: &'static str, purpose: &'static str, query: &'static [&'static str], example: &'static str) -> Route {
    Route { method: "GET", path, kind: "view", weight: "light", purpose, body: &[], query, example, probe: "" }
}
/// A GET that voice must not reach through `run`: the connector's own read, or a page route that answers only the page.
const fn gn(path: &'static str, purpose: &'static str, example: &'static str) -> Route {
    Route { method: "GET", path, kind: "view", weight: "never", purpose, body: &[], query: &[], example, probe: "" }
}

/// Voice may ask, but the act runs only on the user's tap: sign-in and new devices (voice cannot prove who spoke), another machine's
/// key on this PC, another release or fork, and the update mode (the binary that replaces this one need keep none of these rules).
pub const TAP_ALWAYS: [&str; 7] = ["/api/cli-auth/start", "/api/cli-auth/code", "/api/setup/phone", "/api/setup/machine", "/api/versions/use", "/api/versions/fork", "/api/versions/mode"];
/// Run only on the user's own tap and never asked by voice (a sign-in push would follow): `tap` reads true beside weight `never`.
const TAP_ONLY: [&str; 5] = ["/api/people/item", "/api/vpn/reconnect", "/api/vpn/view", "/api/vpn/view/input", "/api/vpn/view/close"];
/// Open to voice unless `voice_acts_need_tap` is on, which makes them `never`.
const NEVER_WITH_TAP: [&str; 4] = ["/api/tree/<project>/step/<id>/approve", "/api/tree/approve-batch", "/api/wait-item/<project>/<id>/done", "/api/connector/answer-by-voice"];

/// The route's weight with the config key `voice_acts_need_tap` as `need_tap`.
pub fn weight(r: &Route, need_tap: bool) -> &'static str {
    if need_tap && NEVER_WITH_TAP.contains(&r.path) { "never" } else { r.weight }
}

/// Does a voice ask for this route wait for the user's tap?
pub fn waits_for_tap(r: &Route, need_tap: bool) -> bool {
    weight(r, need_tap) == "weighty" && (need_tap || TAP_ALWAYS.contains(&r.path))
}

pub static ROUTES: &[Route] = &[
    g("/", "page", "The dashboard page.", "/"),
    g("/index.html", "page", "The dashboard page (same as /).", "/index.html"),
    g("/map.js", "asset", "The Map's script.", "/map.js"),
    g("/manifest.webmanifest", "asset", "The phone app manifest.", "/manifest.webmanifest"),
    g("/fonts/<file>.woff2", "asset", "A font file of the page.", "/fonts/ibm-plex-mono-400-cyrillic-ext.woff2"),
    g("/icon-192.png", "asset", "App icon, 192 px.", "/icon-192.png"),
    g("/icon-512.png", "asset", "App icon, 512 px.", "/icon-512.png"),
    g("/icon-maskable-512.png", "asset", "App icon, 512 px, maskable.", "/icon-maskable-512.png"),
    g("/api/routes", "view", "This list: every route the dashboard serves.", "/api/routes"),
    g("/api/versions", "view", "The Versions page: releases with forks, the version in use, the update mode.", "/api/versions"),
    gn("/api/cores", "The latest CPU reading, which `job ls` and `job top` on this PC take.", "/api/cores"),
    g("/api/status", "view", "The whole dashboard state: jobs, sessions, machine, gauges, and `waiting`, everything that waits on the user.", "/api/status"),
    gq("/api/voice-question/next", "Wait for the next question held for voice: the status' held entries once one was asked after `after`, 204 after `wait` seconds (0 to 50).", &["wait", "after"], "/api/voice-question/next"),
    g("/api/apps", "view", "The Apps tab's tiles: link tiles, then folder apps.", "/api/apps"),
    g("/api/addons", "view", "The inject scripts and service workers of the installed add-on apps.", "/api/addons"),
    g("/api/app-preview/<slug>", "asset", "The preview picture of a link tile.", "/api/app-preview/none"),
    g("/apps/<name>/", "page", "A folder app's page, or one of its files (served sandboxed).", "/apps/none/"),
    gn("/api/people", "The People page: who the user works with, notes about them and points to raise. About real people, so voice and the connector do not read it.", "/api/people"),
    p("/api/people/item", "never", "Mark a point of the People page raised, dropped or open again: the user's own tap only.", &[("person", "string", true), ("item", "string", true), ("state", "string", true), ("token", "string", true)], "/api/people/item", "{}"),
    g("/api/setup", "view", "What the Setup page shows: tools installed or missing.", "/api/setup"),
    g("/api/commands", "view", "The command cards: commands an agent may not run, waiting for the user's tap, and their results.", "/api/commands"),
    g("/api/command-files/<id>", "view", "The files a waiting deletion card would delete.", "/api/command-files/00000000"),
    g("/api/command-output/<id>", "view", "All that a command card's command printed; for a deletion, every path that went.", "/api/command-output/00000000"),
    g("/api/session-go", "view", "The Go card's session records.", "/api/session-go"),
    g("/api/say-all", "view", "Who a message to every session reaches now, and how the last one went: sent, failed, not reachable.", "/api/say-all"),
    g("/api/away/standin", "view", "What the away stand-in is on for, with today's decisions, parks and model calls; or what a switch on would take.", "/api/away/standin"),
    g("/api/away/report", "view", "The text of `job away report`: every switch, what was decided and what is parked.", "/api/away/report"),
    g("/api/nudge-template", "view", "The nudge text and a one-use page token.", "/api/nudge-template"),
    g("/api/job-news", "view", "News lines about jobs since a given time.", "/api/job-news"),
    g("/api/shot/<session>/<image>", "view", "One kept session screenshot.", "/api/shot/00000000/0000000000000000"),
    g("/api/cluster", "page", "The cluster status page (HTML).", "/api/cluster"),
    g("/api/cluster/live", "view", "Live numbers of the cluster machines.", "/api/cluster/live"),
    g("/api/cluster/nodes", "view", "The cluster machine list.", "/api/cluster/nodes"),
    gq("/api/plan-doc/<project>/file", "A file of a project's plan folder (query `path`).", &["path"], "/api/plan-doc/demo/file?path=plan/x.md"),
    g("/api/plan-doc/<project>/overview", "view", "A project's `plan/overview.html`, sandboxed: no script, nothing from the web.", "/api/plan-doc/demo/overview"),
    g("/api/plan-doc/<project>/plan/<file>", "view", "One photo of a project's plan folder.", "/api/plan-doc/demo/plan/x.png"),
    g("/api/tree/<project>", "view", "A project's decision tree: its steps.", "/api/tree/demo"),
    g("/api/tree/<project>/step/<id>", "view", "One step of a decision tree.", "/api/tree/demo/step/root"),
    p("/api/tree/<project>/step/<id>/approve", "weighty", "Approve a planned step, as the Approve tap does.", &[("rev", "string", false)], "/api/tree/demo/step/root/approve", ""),
    p("/api/tree/<project>/step/<id>/answer", "light", "The user's answer to a step that waits.", &[("text", "string", true)], "/api/tree/demo/step/root/answer", "{}"),
    p("/api/tree/approve-batch", "weighty", "Approve several in-repo plans at once.", &[("steps", "array", true)], "/api/tree/approve-batch", "{}"),
    p("/api/wait-item/<project>/<id>/done", "light", "Mark an item of plan/waiting.jsonl done.", &[], "/api/wait-item/demo/x/done", ""),
    p("/api/aside", "light", "Put a waiting item aside until a date or an event.", &[("project", "string", true), ("kind", "string", true), ("id", "string", true), ("until", "string", false), ("when", "string", false)], "/api/aside", "{}"),
    p("/api/aside/back", "light", "Bring a put-aside item back.", &[("project", "string", true), ("kind", "string", true), ("id", "string", true), ("reason", "string", true)], "/api/aside/back", "{}"),
    g("/api/loop/<project>/decisions", "view", "What the loop's stand-in decided and parked for a project.", "/api/loop/demo/decisions"),
    p("/api/loop/<project>", "weighty", "Switch a project's loop on until a time (at most 24 h ahead) or off.", &[("on", "boolean", true), ("until", "number", false)], "/api/loop/demo", "{}"),
    p("/api/loop/<project>/overrule", "light", "Overrule a loop decision, or answer a parked question.", &[("id", "string", true), ("text", "string", false)], "/api/loop/demo/overrule", "{}"),
    gq("/api/project-page", "One project's page data (query `project`).", &["project"], "/api/project-page?project=demo"),
    g("/api/chat", "view", "The chat messages of the dashboard.", "/api/chat"),
    g("/api/bugs", "view", "The upstream bug ledger.", "/api/bugs"),
    g("/api/reviews", "view", "The pull-request review files: each with how many items are decided and where its go stands, or why the file is refused.", "/api/reviews"),
    gn("/api/review/<name>", "One review file for the review page: its items with the server's hashes, the user's decisions, what a go would record, and the go given.", "/api/review/none"),
    p("/api/review/<name>/decide", "never", "The user's decision on one item: approve (with the text as approved), change (with a note) or no_reply (the page only; needs a page token).", &[("token", "string", true), ("item", "string", true), ("hash", "string", true), ("action", "string", true), ("text", "string", false), ("note", "string", false)], "/api/review/none/decide", ""),
    p("/api/review/<name>/go", "never", "The user's go on the last screen: records the list shown, which the acting session reads with `job review go` (the page only; needs a page token). The server posts and pushes nothing.", &[("token", "string", true), ("shown", "string", true)], "/api/review/none/go", ""),
    p("/api/review/<name>/go/force", "never", "The user's second tap, which a go that holds a force push needs (the page only; needs a page token).", &[("token", "string", true), ("shown", "string", true)], "/api/review/none/go/force", ""),
    g("/api/exp-build", "view", "State of the experimental Geant4 build.", "/api/exp-build"),
    gq("/api/pr-view", "One pull request's view (query `repo` as owner/name, and `number`).", &["repo", "number"], "/api/pr-view?repo=owner/name&number=1"),
    g("/api/usage", "view", "Claude usage spend, last 30 days.", "/api/usage"),
    g("/api/tokens", "view", "Token gauge of the Claude sessions.", "/api/tokens"),
    g("/api/vpn/reconnect", "view", "Where a VPN reconnect stands (the helper's `vpn status`); only with `[vpn] reconnect_cmd`.", "/api/vpn/reconnect"),
    p("/api/vpn/reconnect", "never", "The user's Reconnect tap: the helper opens the VPN sign-in page and the user approves on the phone (only with `[vpn] reconnect_cmd`).", &[], "/api/vpn/reconnect", ""),
    gn("/api/vpn/view", "The picture of the open sign-in view: the user's page only, over the private network, with the view's key.", "/api/vpn/view"),
    p("/api/vpn/view", "never", "The user's \"Show the sign-in page\" tap, over the private network only (only with `[vpn] view_cmd`).", &[], "/api/vpn/view", ""),
    p("/api/vpn/view/input", "never", "What the user taps or types on the sign-in page (the opener of the view only).", &[], "/api/vpn/view/input", ""),
    p("/api/vpn/view/close", "never", "Close the sign-in view (the opener of the view only).", &[], "/api/vpn/view/close", ""),
    g("/api/usage-breakdown", "view", "Usage broken down by project or session.", "/api/usage-breakdown"),
    g("/api/workspaces", "view", "The workspaces list.", "/api/workspaces"),
    g("/api/claude-files", "view", "The Claude configuration files, by side.", "/api/claude-files"),
    g("/api/repos", "view", "The GitHub repositories list.", "/api/repos"),
    gq("/api/disk-tree", "Disk use of one drive as a folder tree (query `d`, the drive as a letter and a colon).", &["d"], "/api/disk-tree?d=C:"),
    g("/api/skills", "view", "Each skill's size, loads in 7 days and preloading agent types.", "/api/skills"),
    g("/api/log/<job>", "view", "The log of one job.", "/api/log/0101-100000-aaa1"),
    g("/api/local-chat/<id>", "view", "The conversation of one local-model session, with its state.", "/api/local-chat/none"),
    p("/api/local-chat/<id>/end", "weighty", "End a local-model session: its job or process stops.", &[], "/api/local-chat/none/end", ""),
    g("/api/job-viz/<job>", "view", "One job's live curves (PROGRESS pairs) and picture (VIEW line).", "/api/job-viz/0101-100000-aaa1"),
    p("/api/use", "never", "The page says which tab or sheet was opened, by a name fixed in the code; only a count is kept.", &[("name", "string", true)], "/api/use", "{}"),
    p("/api/probe", "never", "The page's timing of itself, one summary a minute: numbers and fixed labels only, kept in the state folder.", &[("v", "number", true)], "/api/probe", "{}"),
    p("/api/agent-event", "never", "A Claude hook reports a session event (any JSON object; this PC only).", &[], "/api/agent-event", "{}"),
    p("/api/open-session/<id>", "light", "Open a session's Claude link in the browser on this PC.", &[], "/api/open-session/none", ""),
    p("/api/command/arm", "never", "The user's first tap on a card that deletes in a frozen folder; it runs nothing (the page only; needs a page token).", &[("id", "string", true), ("shown", "string", true)], "/api/command/arm", "{}"),
    p("/api/command/delete-frozen", "never", "The user's second tap on an armed card: delete from the frozen folder (the page only; needs a page token).", &[("id", "string", true), ("shown", "string", true)], "/api/command/delete-frozen", "{}"),
    p("/api/command/run", "never", "The user's Run tap on a command card (the page only; needs a page token).", &[("id", "string", true), ("shown", "string", true)], "/api/command/run", "{}"),
    p("/api/command/run-all", "never", "The user's Run all tap: the ready command cards in order, stopping at the first failure (the page only; needs a page token).", &[("cards", "array", true)], "/api/command/run-all", "{}"),
    p("/api/command/ran", "never", "The user's \"I ran it\" on a paste-only card (the page only; needs a page token).", &[("id", "string", true)], "/api/command/ran", "{}"),
    p("/api/command/start", "never", "The user's Start tap on a desk command that is a held job (the page only; needs a page token).", &[("id", "string", true), ("shown", "string", true)], "/api/command/start", "{}"),
    p("/api/command/wait-off", "light", "Take the tap back from a command card that waits for its condition.", &[("id", "string", true)], "/api/command/wait-off", "{}"),
    p("/api/command/dismiss", "light", "Dismiss a command card.", &[("id", "string", true)], "/api/command/dismiss", "{}"),
    p("/api/command/job-dismiss", "light", "Take an ended desk command that was a held job out of the view.", &[("id", "string", true)], "/api/command/job-dismiss", "{}"),
    p("/api/session/go", "weighty", "Press Go on a proposed session: start it.", &[("id", "string", true), ("shown", "string", true)], "/api/session/go", "{}"),
    p("/api/session/new", "weighty", "Start a new session.", &[("place", "string", true), ("dir", "string", true), ("model", "string", true)], "/api/session/new", "{}"),
    p("/api/session/dismiss", "light", "Dismiss a proposed session.", &[("id", "string", true)], "/api/session/dismiss", "{}"),
    p("/api/connector/deliver", "never", "Deliver a message to a session (connector, this PC only).", &[("session_id", "string", true), ("text", "string", true)], "/api/connector/deliver", "{}"),
    p("/api/connector/reply", "never", "A session's reply to a delivery (connector, this PC only).", &[("session_id", "string", true), ("text", "string", true), ("t", "number", true)], "/api/connector/reply", "{}"),
    p("/api/connector/file", "never", "Read or list a project file (connector, this PC only).", &[("op", "string", true), ("path", "string", true)], "/api/connector/file", "{}"),
    p("/api/connector/run", "never", "Run a voice action: at once, or after the user's tap (connector, this PC only).", &[("method", "string", true), ("path", "string", true), ("body", "object", false)], "/api/connector/run", "{}"),
    gn("/api/connector/pending/<id>", "Read the state of a voice action that waits for a tap (connector, this PC only).", "/api/connector/pending/0000000000000000"),
    gn("/api/voice-acts", "The voice actions waiting for the user's tap (the Map's card).", "/api/voice-acts"),
    p("/api/voice-acts/<id>/approve", "never", "Approve a waiting voice action (the page only; needs a page token).", &[("token", "string", true)], "/api/voice-acts/0000000000000000/approve", ""),
    p("/api/voice-acts/<id>/refuse", "never", "Refuse a waiting voice action (the page only; needs a page token).", &[("token", "string", true)], "/api/voice-acts/0000000000000000/refuse", ""),
    p("/api/connector/approve", "never", "Approve a phone sign-in request.", &[("req_id", "string", true), ("code", "string", false)], "/api/connector/approve", "{}"),
    p("/api/connector/refuse", "weighty", "Refuse a phone sign-in request.", &[("req_id", "string", true), ("code", "string", false)], "/api/connector/refuse", "{}"),
    p("/api/connector/check", "never", "Check a sign-in code.", &[("req_id", "string", true), ("code", "string", true)], "/api/connector/check", "{}"),
    p("/api/connector/disconnect", "weighty", "Disconnect the phone connector.", &[], "/api/connector/disconnect", ""),
    p("/api/connector/act", "weighty", "Turn the voice `act` tool on or off.", &[("on", "boolean", true)], "/api/connector/act", "{}"),
    p("/api/connector/answer-by-voice", "weighty", "Turn the switch Answer by voice on or off.", &[("on", "boolean", true)], "/api/connector/answer-by-voice", "{}"),
    p("/api/connector/answer-by-tap", "never", "Turn the switch Answer by tap on or off.", &[("on", "boolean", true)], "/api/connector/answer-by-tap", "{}"),
    p("/api/voice-question/<id>/release", "never", "End a question's hold, so that its selector shows in the app (the page only).", &[], "/api/voice-question/0000000000000000/release", "{}"),
    p("/api/voice-question/ask", "never", "A Claude hook holds a selector question for a voice or tap answer (this PC only).", &[("session_id", "string", true), ("tool_use_id", "string", true), ("questions", "array", true)], "/api/voice-question/ask", "{}"),
    p("/api/voice-question/<id>/answer", "light", "Answer a held selector question: one option label for each question.", &[("answers", "object", true)], "/api/voice-question/0000000000000000/answer", "{}"),
    p("/api/away", "weighty", "Turn away mode on (with a return time) or off.", &[("on", "boolean", true), ("return", "string", false), ("note", "string", false)], "/api/away", "{}"),
    p("/api/nudge", "light", "Nudge the idle sessions to continue.", &[("message", "string", false)], "/api/nudge", "{\"message\": 1}"),
    p("/api/say", "light", "Send one message to one session.", &[("session", "string", true), ("message", "string", true)], "/api/say", "{}"),
    p("/api/say-all", "light", "Send one message to every open session, busy or idle; GET the same path for who got it.", &[("message", "string", true)], "/api/say-all", "{}"),
    p("/api/auto-held", "weighty", "Turn the automatic start of held jobs on or off, or start one now.", &[("on", "boolean", false), ("rush", "boolean", false)], "/api/auto-held", "{}"),
    p("/api/plan-doc/<project>/seen", "light", "Mark plan-doc sections as seen.", &[("keys", "object", true)], "/api/plan-doc/demo/seen", "{\"keys\": {}}"),
    p("/api/waiting/<id>/done", "light", "Mark a waiting item as dealt with.", &[], "/api/waiting/000000000000/done", ""),
    p("/api/projects/<project>/run", "weighty", "Queue a project's run.", &[], "/api/projects/demo/run", ""),
    p("/api/pr-seen", "light", "Mark a pull request as seen.", &[("repo", "string", true), ("number", "integer", true)], "/api/pr-seen", "{}"),
    p("/api/upstream/check", "light", "Check the upstream watch now.", &[], "/api/upstream/check", ""),
    p("/api/upstream/tell", "weighty", "Tell the sessions about upstream news.", &[], "/api/upstream/tell", "{}"),
    p("/api/upstream/<id>/seen", "light", "Mark an upstream item as seen.", &[], "/api/upstream/000000000000/seen", ""),
    p("/api/cli-auth/start", "weighty", "Start a Claude sign-in.", &[], "/api/cli-auth/start", ""),
    p("/api/cli-auth/code", "weighty", "Hand the sign-in code to Claude.", &[("code", "string", true)], "/api/cli-auth/code", "{}"),
    p("/api/setup/install", "weighty", "Install Claude Code from the Setup page.", &[("item", "string", true)], "/api/setup/install", "{}"),
    p("/api/setup/machine", "weighty", "Add a machine for `job run --on`: sets up an ssh key with the password (used once, not kept), lists it for the Map.", &[("host", "string", true), ("user", "string", true), ("password", "string", true)], "/api/setup/machine", "{}"),
    p("/api/setup/phone", "weighty", "Serve the dashboard to your own devices with Tailscale (tailnet only), for the phone.", &[], "/api/setup/phone", "{}"),
    p("/api/versions/use", "weighty", "Switch to another release (restarts the dashboard).", &[("tag", "string", true), ("repo", "string", false)], "/api/versions/use", "{}"),
    p("/api/versions/mode", "weighty", "Set the update mode: auto or stay.", &[("mode", "string", true)], "/api/versions/mode", "{}"),
    p("/api/versions/fork", "weighty", "Add or remove a fork (OWNER/REPO) on the Versions page.", &[("repo", "string", true), ("add", "boolean", false), ("rm", "boolean", false)], "/api/versions/fork", "{}"),
    pq("/api/du/rescan", "light", "Rescan the disk use (query `d` for one drive).", &["d"], "/api/du/rescan?d=none"),
    p("/apps/<name>/api/<path>", "never", "A call to a folder app's own command, passed on by the core with the app's secret (add-on plumbing, not a button).", &[], "/apps/none/api/x", "{}"),
    p("/api/stop/<job>", "weighty", "Stop a running job, or cancel a held one.", &[], "/api/stop/0101-100000-aaa1", ""),
    p("/api/pause/<job>", "light", "Freeze a running job.", &[], "/api/pause/0101-100000-aaa1", ""),
    p("/api/resume/<job>", "light", "Unfreeze a paused job.", &[], "/api/resume/0101-100000-aaa1", ""),
    p("/api/start/<job>", "light", "Start a held job.", &[], "/api/start/0101-100000-aaa1", ""),
    p("/api/again/<job>", "weighty", "Register a finished job again as a held job.", &[], "/api/again/0101-100000-aaa1", ""),
    p("/api/rerun-dep/<job>", "weighty", "Run again the failed run a held job waits for, make the job wait for the new run, and start both.", &[], "/api/rerun-dep/0101-100000-aaa1", ""),
    p("/api/without-dep/<job>", "weighty", "Stop a held job waiting for the failed run, and start it.", &[], "/api/without-dep/0101-100000-aaa1", ""),
    p("/api/hold-ok/<job>", "weighty", "Let a held job start by itself.", &[], "/api/hold-ok/0101-100000-aaa1", ""),
    p("/api/needs-ok/<job>", "weighty", "Make a held job wait for a Start.", &[], "/api/needs-ok/0101-100000-aaa1", ""),
];

/// [`to_json_for`] with the default config.
pub fn to_json() -> Value {
    to_json_for(false)
}

/// The table as the JSON `GET /api/routes` answers, with the config key `voice_acts_need_tap` as `need_tap`. Each action
/// (POST) route says in `tap` whether its voice ask waits for the user's tap, true or false.
pub fn to_json_for(need_tap: bool) -> Value {
    let routes: Vec<Value> = ROUTES
        .iter()
        .map(|r| {
            let mut v = json!({"method": r.method, "path": r.path, "kind": r.kind, "weight": weight(r, need_tap), "purpose": r.purpose, "example": r.example});
            if !r.query.is_empty() {
                v["query"] = json!(r.query);
            }
            if r.method == "POST" {
                v["tap"] = json!(waits_for_tap(r, need_tap));
                if TAP_ONLY.contains(&r.path) {
                    v["tap"] = json!(true);
                }
                v["body"] = r.body.iter().map(|(n, t, req)| json!({"name": n, "type": t, "required": req})).collect();
            }
            v
        })
        .collect();
    json!({"routes": routes})
}
