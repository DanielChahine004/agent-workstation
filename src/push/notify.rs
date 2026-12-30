//! What the push add-on pushes on: the events of Python's `Notifier` (job.py), read from the core's `/api/status` answer instead of
//! from the sampler. One `step` per status sample. The first sample only primes the state, so a restart announces no old news.
//!
//! Flow: status sample -> `step` (finished, needs you, job, idle, collision, memory, memory guard, question, scheduled task,
//! compaction, upstream, pull request, new waiting item) -> `send` (who wants this kind, rate limit, tag) -> `Msg` list -> the sender thread.
//!
//! Left out (see apps/push/README.md): the `waiting` alerts (Python switches them off, `WAITING_ALERTS = False`), the `project` kind
//! (Python's target-slip watcher has no counterpart in the Rust core), and the CI triage class in a "CI failed" text.

use crate::core::record::JobState;
use crate::web::waiting::NEWS_S;
use super::store::Store;
use crate::web::labels::{label_of_main, last_log_line, nice_job};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::core::record::LIVE;
const QA_PUSH_AFTER_S: f64 = 60.0;
/// A VPN notice older than this is not pushed.
const VPN_NEWS_S: f64 = 1800.0;
/// The most of a waiting item's text a push shows.
const WAIT_BODY: usize = 120;
const COMPACT_AT: [usize; 2] = [10, 12];
const MEM_ALERT_SWAP_FREE: f64 = (1u64 << 30) as f64;
const MEM_ALERT_PSI: f64 = 25.0;
const MEM_CALM_SWAP_FREE: f64 = (2u64 << 30) as f64;
const MEM_CALM_PSI: f64 = 5.0;
const URGENT: [&str; 4] = ["needs_you", "question", "waiting", "upstream"];

/// One push to send: the subscriptions it goes to, the payload and the urgency.
#[derive(Debug, Clone)]
pub struct Msg {
    pub subs: Vec<Value>,
    pub payload: Value,
    pub urgency: &'static str,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("") // fallback: an absent text reads as empty, as Python's `.get(k) or ""`
}

fn num(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0) // fallback: an absent number reads as 0, as Python's `.get(k) or 0`
}

fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) // fallback: an absent list is empty, as Python's `.get(k) or []`
}

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// An agent's name for a notification; a bare session-id prefix is replaced by its project.
pub fn agent_title(a: &Value) -> String {
    let n = text(a, "name");
    let hex8 = n.len() == 8 && n.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
    if !n.is_empty() && !hex8 {
        n.to_string()
    } else {
        let p = text(a, "project_label");
        if p.is_empty() { "An agent".to_string() } else { p.to_string() }
    }
}

pub fn dur_words(s: f64) -> String {
    let s = s.max(0.0).round_ties_even() as i64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

fn gb(b: f64) -> String {
    format!("{:.1} GB", b / (1u64 << 30) as f64)
}

/// First sentence-ish clip of an agent's last text, for a finished agent that has no `summary`.
fn first_line(t: &str) -> String {
    let l = t.lines().map(str::trim).find(|l| l.chars().filter(|c| c.is_alphabetic()).count() >= 3 && !l.starts_with(['|', '#'])).unwrap_or("");   // fallback: no usable line gives an empty text, and the caller then says Finished.
    let l = l.trim_start_matches(['>', '-', '*', '+', ' ']).replace(['*', '`'], "");
    if l.chars().count() <= 140 { l } else { format!("{}…", chars(&l, 139).trim_end()) }
}

#[derive(Default)]
struct GhCur {
    open: HashMap<String, Value>,
    req: HashSet<String>,
    bad: HashSet<String>,
}

pub struct Notifier {
    store: Arc<Store>,
    pub out: Vec<Msg>,
    primed: bool,
    status: HashMap<String, String>,
    busy_since: HashMap<String, f64>,
    jobs: HashMap<String, String>,
    idle_since: Option<f64>,
    idle_sent: bool,
    pairs: HashSet<(String, String)>,
    pair_sent: HashMap<(String, String), f64>,
    sent: HashMap<(String, String), f64>,
    sent_ev: HashMap<(String, String, String, String), f64>,
    hourly: VecDeque<f64>,
    urgent_hourly: VecDeque<f64>,
    needs_sent: HashMap<String, String>,
    q_sent: HashSet<String>,
    q_primed: bool,
    sched_sent: HashSet<String>,
    sched_primed: bool,
    cmp_sent: HashSet<(String, usize)>,
    cmp_primed: bool,
    up_sent: HashSet<String>,
    up_primed: bool,
    up_ok: Option<bool>,
    gh_prev: Option<GhCur>,
    mem_episode: bool,
    mg_seen: HashSet<(String, String)>,
    mg_primed: bool,
}

impl Notifier {
    pub fn new(store: Arc<Store>) -> Notifier {
        Notifier {
            store,
            out: vec![],
            primed: false,
            status: HashMap::new(),
            busy_since: HashMap::new(),
            jobs: HashMap::new(),
            idle_since: None,
            idle_sent: true,
            pairs: HashSet::new(),
            pair_sent: HashMap::new(),
            sent: HashMap::new(),
            sent_ev: HashMap::new(),
            hourly: VecDeque::new(),
            urgent_hourly: VecDeque::new(),
            needs_sent: HashMap::new(),
            q_sent: HashSet::new(),
            q_primed: false,
            sched_sent: HashSet::new(),
            sched_primed: false,
            cmp_sent: HashSet::new(),
            cmp_primed: false,
            up_sent: HashSet::new(),
            up_primed: false,
            up_ok: None,
            gh_prev: None,
            mem_episode: false,
            mg_seen: HashSet::new(),
            mg_primed: false,
        }
    }

    /// Python `_send`: false when nothing was sent (not primed, nobody wants this kind, or rate-limited).
    #[allow(clippy::too_many_arguments)]
    fn send(&mut self, now: f64, who: &str, kind: &str, title: &str, body: &str, url: &str, open_url: Option<&str>, job: Option<&str>, primed: Option<bool>) -> bool {
        if !primed.unwrap_or(self.primed) {   // fallback: no override means the notifier's own primed state
            return false;
        }
        let subs = self.store.targets(kind, now);
        if subs.is_empty() {
            return false;
        }
        let urgent = URGENT.contains(&kind);
        let (hourly, cap) = if urgent { (&mut self.urgent_hourly, 60) } else { (&mut self.hourly, 20) };
        while hourly.front().is_some_and(|t| now - t > 3600.0) {
            hourly.pop_front();
        }
        let ev = (who.to_string(), kind.to_string(), title.to_string(), body.to_string());
        let limited = if urgent { now - self.sent_ev.get(&ev).copied().unwrap_or(0.0) < 120.0 || hourly.len() >= cap } else { now - self.sent.get(&(who.to_string(), kind.to_string())).copied().unwrap_or(0.0) < 120.0 || hourly.len() >= cap };   // fallback: never sent before counts as time 0, as Python dict.get(key, 0)
        if limited {
            eprintln!("push: rate-limited: {kind} {who}");
            return false;
        }
        self.sent.insert((who.to_string(), kind.to_string()), now);
        if urgent {
            self.sent_ev.insert(ev, now);
            self.sent_ev.retain(|_, t| now - *t <= 3600.0);
        }
        hourly.push_back(now);
        let tag = match kind {
            "finished" | "needs_you" | "question" => format!("agent-{who}"),
            "job" => format!("job-{who}"),
            "idle" => "idle".to_string(),
            _ => format!("{kind}-{who}"),
        };
        let payload = make_payload(title, body, &tag, kind, url, open_url, job);
        self.out.push(Msg { subs, payload, urgency: if kind == "needs_you" || kind == "question" { "high" } else { "normal" } });
        true
    }

    /// One status sample (`st`: the answer of `/api/status`; `now`: the wall clock).
    pub fn step(&mut self, st: &Value, now: f64) {
        self.step_core(st, now);
        self.step_memory(&st["machine"], now);
        self.step_memguard(list(st, "jobs"), now);
        self.step_disks(list(&st["machine"]["disks"], "warned"), now);
        self.step_vpn(st.get("vpn").unwrap_or(&Value::Null), now);   // fallback: no vpn block means no `[vpn]` table, so no notices
        self.step_waiting(st, now);
        self.step_questions(list(st, "agents"), st.get("t").and_then(Value::as_f64).unwrap_or(now), now);   // fallback: a sample with no time is stamped with the clock
        self.step_sched(list(st, "scheduled"), now);
        self.step_compactions(list(st, "agents"), now);
        self.step_upstream(st.get("upstream").unwrap_or(&Value::Null), now);   // fallback: no upstream block means no news and a fine check
        if let Some(gh) = st.get("github").filter(|g| g.get("error").is_none_or(Value::is_null) && g.get("needs").is_some_and(Value::is_array)) {
            self.step_github(gh, now);
        }
        self.primed = true;
    }

    fn step_core(&mut self, st: &Value, now: f64) {
        let t = st.get("t").and_then(Value::as_f64).unwrap_or(now);   // fallback: a sample with no time is stamped with the clock
        let agents = list(st, "agents");
        let by_id: HashMap<&str, &Value> = agents.iter().map(|a| (text(a, "id"), a)).collect();
        for a in agents {
            let (id, status) = (text(a, "id").to_string(), text(a, "status").to_string());
            let prev = self.status.get(&id).cloned();
            if status == "busy" && prev.as_deref() != Some("busy") {
                self.busy_since.insert(id.clone(), num(a, "status_t"));
            }
            let asks = !list(a, "asks").is_empty();
            if prev.as_deref() == Some("busy") && status == "idle" && !asks && num(a, "status_t") - self.busy_since.get(&id).copied().unwrap_or(num(a, "status_t")) >= 30.0 {   // fallback: a busy start never seen counts the finish as instant, so no push
                let summary = text(a, "summary");
                let body = if !summary.is_empty() { summary.to_string() } else { Some(first_line(text(a, "last_text"))).filter(|s| !s.is_empty()).unwrap_or_else(|| "Finished.".into()) };   // fallback: summary, else the first line of the last text, else Finished., as Python
                self.send(now, &id, "finished", &format!("{} finished", agent_title(a)), &body, &format!("/#agent-{id}"), a.get("open_url").and_then(Value::as_str), None, None);
            }
            self.status.insert(id.clone(), status);
            // a hook event the agent is waiting on, announced once per message
            if a.get("needs_you").and_then(Value::as_bool) == Some(true) && !asks {
                let key = format!("{}|{}", text(a, "needs_msg"), text(a, "needs_plain"));
                if self.needs_sent.get(&id) != Some(&key) {
                    self.needs_sent.insert(id.clone(), key);
                    let body = Some(text(a, "needs_plain")).filter(|s| !s.is_empty()).unwrap_or("Waiting for your answer.");   // fallback: no plain text of the hook message means Python's generic line
                    self.send(now, &id, "needs_you", &format!("{} needs you", agent_title(a)), body, &format!("/#agent-{id}"), a.get("open_url").and_then(Value::as_str), None, None);
                }
            } else {
                self.needs_sent.remove(&id);
            }
        }
        for j in list(st, "jobs") {
            let (id, s) = (text(j, "id").to_string(), text(j, "state").to_string());
            let old = self.jobs.get(&id).cloned();
            let live = |x: &str| LIVE.contains(&x);
            // a job that started and ended between two samples is seen first as finished
            if !live(&s) && (old.as_deref().is_some_and(live) || (old.is_none() && self.primed && t - num(j, "ended") < 60.0)) {
                // a check's no is an answer, not news; a fault and a broken setup are
                let broke = matches!(text(j, "fail_kind"), "broke" | "setup");
                if broke || (s == "held" && j.get("blocked").is_some_and(|b| !b.is_null() && b != "")) || (s == "done" && num(j, "elapsed") >= 300.0) {
                    let ok = s == "done";
                    let nm = nice_job(j.get("name").and_then(Value::as_str));
                    let title = if ok {
                        format!("{nm} finished ({})", dur_words(num(j, "elapsed")))
                    } else if s == "held" {
                        format!("{nm} could not start")
                    } else if s == JobState::BadSetup.as_str() {
                        format!("{nm}: setup broken")
                    } else if s == "failed" {
                        format!("{nm} failed")
                    } else {
                        format!("{nm} stopped unexpectedly")
                    };
                    let why = if ok {
                        None
                    } else if s == "held" {
                        j.get("blocked").and_then(Value::as_str).map(str::to_string)
                    } else {
                        Some(last_log_line(text(j, "log")))
                    };
                    let body = [label_of_main(j.get("project").and_then(Value::as_str)), why].into_iter().flatten().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");   // fallback: a job with no project label or no reason shows only the other part
                    let opener = by_id.get(text(j, "session")).and_then(|a| a.get("open_url")).and_then(Value::as_str);
                    let body = if body.is_empty() { if ok { "Done." } else { "Check the log." }.to_string() } else { body };
                    self.send(now, &id, "job", &title, &body, &format!("/#job-{id}"), opener, Some(&id), None);
                }
            }
            self.jobs.insert(id, s);
        }
        let anything = agents.iter().any(|a| text(a, "status") == "busy") || list(st, "jobs").iter().any(|j| LIVE.contains(&text(j, "state")));
        if anything {
            self.idle_since = None;
            self.idle_sent = false;
        } else {
            if !self.primed {
                self.idle_sent = true; // idle at start-up: stay quiet until something has run
            }
            let since = *self.idle_since.get_or_insert(t);
            if !self.idle_sent && t - since >= 600.0 {
                self.idle_sent = true;
                self.send(now, "pc", "idle", "PC is idle", "Nothing has run for 10 min", "/", None, None, None);
            }
        }
        let colls = list(st, "agent_collisions");
        for c in colls {
            let project = text(c, "project");
            let names: Vec<&str> = list(c, "agents").iter().filter_map(Value::as_str).collect();
            let fresh = names.iter().any(|n| !self.pairs.contains(&(project.to_string(), n.to_string())) && t - self.pair_sent.get(&(project.to_string(), n.to_string())).copied().unwrap_or(0.0) >= 3600.0);   // fallback: a pair never announced counts as time 0, as Python dict.get(key, 0)
            if fresh && self.primed && !names.is_empty() {
                for n in &names {
                    self.pair_sent.insert((project.to_string(), n.to_string()), t);
                }
                let who = if names.len() > 2 { format!("{} and {} are all", names[..names.len() - 1].join(", "), names[names.len() - 1]) } else { format!("{} are both", names.join(" and ")) };
                let shared = list(c, "files").iter().take(3).filter_map(Value::as_str).map(words).collect::<Vec<_>>().join(", ");
                let label = Some(text(c, "label")).filter(|l| !l.is_empty()).map(str::to_string).or_else(|| label_of_main(Some(project))).unwrap_or_else(|| project.to_string());   // fallback: the label, else the project's, else its raw name, as Python
                let body = if shared.is_empty() { "The agents may overwrite each other's changes".to_string() } else { format!("Both changed {shared}") };
                self.send(now, &format!("{project}|{}", names.join(",")), "collision", &format!("{who} editing {label}"), &body, "/", None, None, None);
            }
        }
        self.pairs = colls.iter().flat_map(|c| list(c, "agents").iter().filter_map(Value::as_str).map(|n| (text(c, "project").to_string(), n.to_string())).collect::<Vec<_>>()).collect();
    }

    fn step_memory(&mut self, m: &Value, now: f64) {
        let (sf, st, psi) = (m.get("swap_free").and_then(Value::as_f64), num(m, "swap_total"), m.get("psi_full").and_then(Value::as_f64));
        let low = st > 0.0 && sf.is_some_and(|f| f < MEM_ALERT_SWAP_FREE);
        let high = psi.is_some_and(|p| p >= MEM_ALERT_PSI);
        if !self.mem_episode {
            if low || high {
                self.mem_episode = true;
                let mut bits = vec![];
                if low {
                    bits.push(format!("swap {} of {} free", gb(sf.unwrap_or(0.0)), gb(st)));   // fallback: low is only true when the reading exists
                }
                if high {
                    bits.push(format!("programs stalled waiting for memory {:.0}% of the last minute", psi.unwrap_or(0.0)));   // fallback: high is only true when the reading exists
                }
                if let (Some(u), c) = (m.get("jobs_mem").and_then(Value::as_f64), num(m, "jobs_cap")) {
                    if c > 0.0 {
                        bits.push(format!("jobs hold {} of their {} cap", gb(u), gb(c)));
                    }
                }
                self.send(now, "memory", "job", "Memory is running out", &format!("{}. New jobs wait; pause or stop a big one to free memory.", bits.join("; ")), "/", None, None, Some(true));
            }
        } else if (st == 0.0 || sf.is_none_or(|f| f >= MEM_CALM_SWAP_FREE)) && psi.is_none_or(|p| p < MEM_CALM_PSI) {
            self.mem_episode = false;
        }
    }

    fn step_memguard(&mut self, jobs: &[Value], now: f64) {
        for j in jobs {
            for (key, word) in [("auto_paused", "Paused by the memory guard"), ("auto_resumed", "Resumed by the memory guard")] {
                let Some(ev) = j.get(key).filter(|e| e.is_object()) else { continue };
                let id = (text(j, "id").to_string(), format!("{key}{}", num(ev, "t")));
                if !self.mg_seen.insert(id) {
                    continue;
                }
                if self.mg_primed {
                    let body = if key == "auto_paused" { text(ev, "reason").to_string() } else { format!("after {} s frozen", num(ev, "after")) };
                    let name = Some(text(j, "name")).filter(|n| !n.is_empty()).unwrap_or(text(j, "id"));   // fallback: a job with no name is shown by its id, as Python
                    self.send(now, text(j, "id"), "job", &format!("{word}: {name}"), &body, "/", None, Some(text(j, "id")), None);
                }
            }
        }
        self.mg_primed = true;
    }

    /// The low-disk notices of `machine.disks.warned` (`run::diskwarn`), one push per crossing. No priming and no rate limit: the
    /// server raises each once, and the mark on disk says which went out; with nobody to tell (none subscribed, all snoozed) it
    /// is tried again at the next sample.
    fn step_disks(&mut self, warned: &[Value], now: f64) {
        for w in warned {
            let (disk, Some(at), body) = (text(w, "disk"), w.get("warned_at").and_then(Value::as_f64), text(w, "notice")) else {
                eprintln!("push: a disk warning with no warned_at, not sent: {w}");
                continue;
            };
            if self.store.disk_sent(disk) == Some(at) {
                continue;
            }
            // the kind "job", as the memory alert: every subscribed device has it
            let subs = self.store.targets("job", now);
            if subs.is_empty() {
                continue;
            }
            let payload = make_payload("Disk space low", body, &format!("disk-{disk}"), "disk", "/", None, None);
            self.out.push(Msg { subs, payload, urgency: "normal" });
            if let Err(e) = self.store.mark_disk_sent(disk, at) {
                eprintln!("push: {e}: the disk notice may be sent again after a restart");
            }
        }
    }

    /// The notices of `vpn.notices` (`web::vpn`), each pushed once. A tap opens the dashboard's Map, at the Reconnect button where
    /// there is one (it starts nothing by itself), never the sign-in page: an alert is read on a phone. As the disk notices: no
    /// priming, the mark on disk says what went out, and with nobody to tell it is tried again, until the line is too old to be news.
    fn step_vpn(&mut self, vpn: &Value, now: f64) {
        for n in list(vpn, "notices") {
            let (kind, Some(at), body) = (text(n, "kind"), n.get("t").and_then(Value::as_f64), text(n, "text")) else {
                eprintln!("push: a VPN notice with no time, not sent: {n}");
                continue;
            };
            let mark = format!("vpn-{kind}");
            // each opening of the sign-in view is its own notification: a later one must not replace an earlier one on the phone
            let tag = if kind == "view" { format!("{mark}-{at}") } else { mark.clone() };
            if now - at > VPN_NEWS_S || self.store.disk_sent(&mark).is_some_and(|sent| sent >= at) {
                continue;
            }
            let subs = self.store.targets("job", now);
            if subs.is_empty() {
                continue;
            }
            let payload = make_payload("Cluster VPN", body, &tag, "vpn", "/#vpn", None, None);
            self.out.push(Msg { subs, payload, urgency: if kind == "view" { "high" } else { "normal" } });
            if let Err(e) = self.store.mark_disk_sent(&mark, at) {
                eprintln!("push: {e}: the VPN notice may be sent again after a restart");
            }
        }
    }

    /// One push for each new waiting item (status `wait_notices`), under the choice "An agent needs me". The mark is kept, so a
    /// restart of either side repeats none.
    fn step_waiting(&mut self, st: &Value, now: f64) {
        let agents = list(st, "agents");
        for n in list(st, "wait_notices") {
            let (key, Some(at)) = (text(n, "key"), n.get("t").and_then(Value::as_f64)) else {
                eprintln!("push: a waiting notice with no time, not sent: {n}");
                continue;
            };
            let mark = format!("wait:{key}");
            if now - at > NEWS_S || self.store.disk_sent(&mark).is_some_and(|sent| sent >= at) {
                continue;
            }
            let subs = self.store.targets("needs_you", now);
            if subs.is_empty() {
                continue;
            }
            let mut body = text(n, "text").to_string();
            if body.chars().count() > WAIT_BODY {
                body = format!("{}\u{2026}", chars(&body, WAIT_BODY - 1).trim_end());
            }
            let url = if matches!(text(n, "kind"), "step" | "plan") { format!("/#tree-{}", text(n, "project")) } else { "/".to_string() };
            let open_url = agents.iter().find(|a| n["session"].is_string() && a["id"] == n["session"]).and_then(|a| a.get("open_url")).and_then(Value::as_str);
            let project = Some(text(n, "project_label")).filter(|p| !p.is_empty()).unwrap_or("this PC");   // fallback: a command of no project is the PC's
            let payload = make_payload(&format!("Waiting on you: {project}"), &body, &mark, "needs_you", &url, open_url, None);
            self.out.push(Msg { subs, payload, urgency: "high" });
            if let Err(e) = self.store.mark_disk_sent(&mark, at) {
                eprintln!("push: {e}: the notice may be sent again after a restart");
            }
        }
    }

    fn step_questions(&mut self, agents: &[Value], t: f64, now: f64) {
        let mut live = HashSet::new();
        for a in agents {
            for k in list(a, "asks") {
                let kid = text(k, "id").to_string();
                live.insert(kid.clone());
                if self.q_sent.contains(&kid) || t - num(k, "t") < QA_PUSH_AFTER_S {
                    continue;
                }
                if !self.q_primed || self.sent.get(&(text(a, "id").to_string(), "needs_you".into())).copied().unwrap_or(0.0) >= num(k, "t") - 5.0 {   // fallback: never sent before counts as time 0, as Python dict.get(key, 0)
                    self.q_sent.insert(kid);
                    continue;
                }
                let qs = list(k, "questions");
                let first = qs.first().map(|q| text(q, "question")).unwrap_or("");   // fallback: a question with no entries has no first text, as Python
                let more = if qs.len() > 1 { format!(" (+{} more)", qs.len() - 1) } else { String::new() };
                let id = text(a, "id");
                if self.send(now, id, "question", &format!("{} asked you", agent_title(a)), &format!("The question selector is up in its session: {first}{more}"), &format!("/#agent-{id}"), a.get("open_url").and_then(Value::as_str), None, None) {
                    self.q_sent.insert(kid);
                }
            }
        }
        self.q_sent.retain(|k| live.contains(k));
        self.q_primed = true;
    }

    fn step_sched(&mut self, tasks: &[Value], now: f64) {
        let mut failed = HashSet::new();
        for t in tasks {
            let Some(r) = list(t, "runs").first() else { continue };
            if text(r, "state") != "failed" {
                continue;
            }
            let key = format!("{}/{}", text(t, "name"), text(r, "id"));
            failed.insert(key.clone());
            if self.sched_sent.contains(&key) {
                continue;
            }
            if !self.sched_primed || self.store.targets("sched", now).is_empty() {
                self.sched_sent.insert(key);
            } else {
                let reason = Some(text(r, "reason")).filter(|s| !s.is_empty()).unwrap_or("The scheduled run failed.");   // fallback: a run with no reason gets Python's generic line
                if self.send(now, text(t, "name"), "sched", &format!("{} failed", text(t, "name")), reason, "/", None, None, Some(true)) {
                    self.sched_sent.insert(key);
                }
            }
        }
        self.sched_sent.retain(|k| failed.contains(k));
        self.sched_primed = true;
    }

    fn step_compactions(&mut self, agents: &[Value], now: f64) {
        for a in agents {
            let n = list(a, "compactions").len();
            let id = text(a, "id").to_string();
            let todo: Vec<usize> = COMPACT_AT.iter().copied().filter(|t| n >= *t && !self.cmp_sent.contains(&(id.clone(), *t))).collect();
            let Some(last) = todo.last().copied() else { continue };
            if !self.cmp_primed || self.store.targets("waiting", now).is_empty() {
                self.cmp_sent.extend(todo.iter().map(|t| (id.clone(), *t)));
            } else {
                let name = Some(text(a, "name")).filter(|n| !n.is_empty()).unwrap_or("A session");   // fallback: a session with no name is called A session, as Python
                let word = if last >= COMPACT_AT[1] { "now" } else { "soon" };
                if self.send(now, &format!("{id}:{last}"), "waiting", &format!("{name}: replace {word}"), &format!("{n} compactions: replace this session with a fresh one."), "/", a.get("open_url").and_then(Value::as_str), None, Some(true)) {
                    self.cmp_sent.extend(todo.iter().map(|t| (id.clone(), *t)));
                }
            }
        }
        self.cmp_primed = true;
    }

    fn step_upstream(&mut self, block: &Value, now: f64) {
        let mut live = HashSet::new();
        for n in list(block, "news") {
            let id = text(n, "id").to_string();
            live.insert(id.clone());
            if self.up_sent.contains(&id) {
                continue;
            }
            // old news, or nobody to tell: counts as sent; otherwise it counts once it went out
            if !self.up_primed || self.store.targets("upstream", now).is_empty() || self.send(now, &id, "upstream", text(n, "source"), text(n, "text"), "/#upstream", None, None, Some(true)) {
                self.up_sent.insert(id);
            }
        }
        self.up_sent.retain(|k| live.contains(k));
        let ok = block.get("ok").and_then(Value::as_bool) != Some(false);
        if ok || !self.up_primed || self.store.targets("upstream", now).is_empty() {
            self.up_ok = Some(ok);
        } else if self.up_ok != Some(false) {
            let first = list(block, "errors").first().and_then(Value::as_str).unwrap_or("see the dashboard");   // fallback: no error text says to see the dashboard, as Python
            if self.send(now, "check", "upstream", "Upstream check failed", first, "/#upstream", None, None, Some(true)) {
                self.up_ok = Some(false);
            }
        }
        self.up_primed = true;
    }

    fn step_github(&mut self, gh: &Value, now: f64) {
        let key = |i: &Value| format!("{}#{}", text(i, "repo"), i.get("number").map_or(String::new(), |n| n.to_string().trim_matches('"').to_string()));   // fallback: a PR with no number has an empty one in its key
        let own: Vec<&Value> = list(gh, "needs").iter().chain(list(gh, "waiting")).filter(|i| text(i, "reason") != "review_requested").collect();
        let cur = GhCur {
            open: own.iter().map(|i| (key(i), (*i).clone())).collect(),
            req: list(gh, "needs").iter().filter(|i| text(i, "reason") == "review_requested").map(key).collect(),
            bad: list(gh, "ci").iter().filter(|i| text(i, "reason") == "ci_failing").map(|i| text(i, "repo").to_string()).collect(),
        };
        let Some(prev) = self.gh_prev.take() else {
            self.gh_prev = Some(cur); // the first poll only primes
            return;
        };
        let why = |r: &str| match r {
            "changes_requested" => Some("changes requested"),
            "ci_failing" => Some("CI failed"),
            "conflict" => Some("merge conflict"),
            _ => None,
        };
        let mut sends: Vec<(String, String, String, String)> = vec![];
        for (k, i) in &cur.open {
            let (p, lab) = (prev.open.get(k), text(i, "repo_label"));
            let rank = i.get("rank").and_then(Value::as_i64);
            if rank == Some(0) && (p.is_none() || p.and_then(|p| p.get("rank")).and_then(Value::as_i64) != Some(0) || p.map(|p| text(p, "status")) != Some(text(i, "status"))) {
                let word = why(text(i, "reason")).map(str::to_string).unwrap_or_else(|| text(i, "status").to_lowercase());   // fallback: a reason with no wording shows the status in lower case, as Python
                sends.push((k.clone(), format!("{lab} PR: {word}"), text(i, "title").to_string(), text(i, "url").to_string()));
            } else if p.is_some_and(|p| text(p, "ci") == "failing") && text(i, "ci") == "passing" {
                sends.push((k.clone(), format!("{lab} PR: CI passing again"), text(i, "title").to_string(), text(i, "url").to_string()));
            }
        }
        let recent: HashMap<String, &Value> = list(gh, "recent").iter().map(|i| (key(i), i)).collect();
        for k in prev.open.keys() {
            if !cur.open.contains_key(k) {
                if let Some(i) = recent.get(k) {
                    let w = if text(i, "reason") == "merged" { "merged" } else { "closed" };
                    sends.push((k.clone(), format!("{} PR {w}", text(i, "repo_label")), text(i, "title").to_string(), text(i, "url").to_string()));
                }
            }
        }
        for i in list(gh, "needs") {
            if text(i, "reason") == "review_requested" && !prev.req.contains(&key(i)) {
                let by = Some(text(i, "by")).filter(|b| !b.is_empty()).unwrap_or("someone");   // fallback: a review request from nobody known says someone, as Python
                sends.push((key(i), format!("{}: review requested", text(i, "repo_label")), format!("{} · from {by}", text(i, "title")), text(i, "url").to_string()));
            }
        }
        for i in list(gh, "ci") {
            if text(i, "reason") == "ci_failing" && !prev.bad.contains(text(i, "repo")) {
                let head = Some(text(i, "headline")).filter(|h| !h.is_empty()).unwrap_or("A check failed.");   // fallback: a failing check with no headline gets Python's generic line
                sends.push((format!("ci:{}", text(i, "repo")), format!("{}: {} CI failing", text(i, "name"), text(i, "branch")), head.to_string(), text(i, "url").to_string()));
            }
        }
        for (who, title, body, url) in sends {
            self.send(now, &who, "pr", &title, &body, "/", Some(&url), None, Some(true));
        }
        self.gh_prev = Some(cur);
    }
}

/// A file name as words: `score_dose.py` -> `score dose` (Python `_words`).
fn words(name: &str) -> String {
    let s = name.replace('\\', "/");
    let s = s.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();   // fallback: rsplit always yields a first piece
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\.[A-Za-z0-9]{1,5}$").expect("fixed pattern"));
    let s = if !s.starts_with('.') && re.is_match(&s) { s.rsplit_once('.').map_or(s.clone(), |(a, _)| a.to_string()) } else { s };   // fallback: a name with no extension stays whole
    static SPACED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let w = SPACED.get_or_init(|| regex::Regex::new(r"[_\-.\s]+").expect("fixed pattern")).replace_all(&s, " ").trim().to_string();
    if w.is_empty() { name.to_string() } else { w }
}

/// Python `make_payload`: the fields the service worker reads, kept under about 3 kB.
pub fn make_payload(title: &str, body: &str, tag: &str, kind: &str, url: &str, open_url: Option<&str>, job: Option<&str>) -> Value {
    let mut p = Map::new();
    p.insert("title".into(), json!(chars(title, 120)));
    p.insert("body".into(), json!(chars(body, 400)));
    p.insert("tag".into(), json!(chars(tag, 120)));
    p.insert("kind".into(), json!(kind));
    p.insert("url".into(), json!(url));
    p.insert("open_url".into(), json!(open_url));
    p.insert("job".into(), json!(job));
    loop {
        let b = p["body"].as_str().unwrap_or("").to_string();   // fallback: the body was set as text just above
        if serde_json::to_string(&p).expect("JSON serialises").len() <= 3000 || b.chars().count() <= 20 {
            break;
        }
        p.insert("body".into(), json!(chars(&b, b.chars().count() / 2)));
    }
    Value::Object(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_helpers() {
        assert_eq!(dur_words(5.0), "5s");
        assert_eq!(dur_words(0.0), "0s");
        assert_eq!(dur_words(60.0), "1m");
        assert_eq!(dur_words(3725.0), "1h 2m");
        assert_eq!(words("src/score_dose.py"), "score dose");
        assert_eq!(words("README.md"), "README");
        assert_eq!(agent_title(&json!({"name": "0a1b2c3d", "project_label": "Alpha"})), "Alpha");
        assert_eq!(agent_title(&json!({"name": "Beta"})), "Beta");
        assert_eq!(agent_title(&json!({})), "An agent");
        let p = make_payload("t", &"x".repeat(5000), "tag", "job", "/", None, None);
        assert_eq!(p["body"].as_str().unwrap().len(), 400);
    }
}
