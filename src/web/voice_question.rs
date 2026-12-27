//! Answering a session's selector question by voice (spec `plan/specs/voice_question_routes.md`) or by a tap on the dashboard
//! (switch "Answer by tap", `connector/tapq.json`, on until stored off; spec `plan/specs/tapanswer.md`). With the tap
//! switch on, an ask is held with no call needed until it is answered (see "The hook's reply contract"), its status entry says `tap`, `POST /api/voice-question/<id>/release`
//! ends the hold, and the finished ask stays listed in `questions.answered` for [`KEEP_S`]: "sent" only once the waiting request
//! took the answer, "nobody" when that request is gone. The switch for voice and its condition are for voice only.
//! What became of an ask is also remembered while the transcript still shows it unanswered ([`Past`]): an answer the
//! session took, by tap or voice, keeps it off the list and the session marked `answered_tap` until the session moves on; a hold that ended lists
//! it as `lapsed` (when, and why), since no request waits for an answer to it any more. A hook whose body says `other: true`
//! passes a typed answer on, so the page's typed answer (only the page's) is taken for that ask: at most [`FREE_TEXT_MAX`]
//! characters, no control character.
//!
//! # The hook's reply contract
//!
//! The hook posts one body, the same every time for one ask:
//! `{"session_id":"5f0c...","tool_use_id":"toolu_01AB","questions":[...],"other":true}`. Each request is held at most `tap_hold`
//! (10 minutes), so no connection stays open for days; the hook posts again until a reply ends the ask. The server matches a
//! post to its ask by `session_id`, `tool_use_id` and `questions` (all equal): same id, same card, same place in the list,
//! `t` (asked at) unchanged, no new alert. The replies, each with status 200 unless said:
//!
//! - `{"state":"held","ask":"9f2c4a1b7e0d5c33"}`: this request's hold ran out; post the same body again at once. The ask stays
//!   listed and answerable for [`GRACE_S`] seconds without a request; after that it is lapsed, as when the session ended.
//! - `{"state":"released"}`: "Show it there now": show the app's selector.
//! - `{"state":"answered","answers":{"Merge it now?":"Wait"},"source":"page","typed":[],
//!   "additionalContext":"Answered through the dashboard page, not in the Claude app."}`: `source` is `page` or `voice`;
//!   `additionalContext` only for a page tap. An answer given while no request waits is kept for the next one, also over a
//!   restart of the server.
//!
//! Also: `{"state":"off"}` (neither switch holds: show the selector), `{"state":"timeout"}` (held for voice only, not renewed:
//! show the selector), `{"state":"superseded","ask":ID}` (another request for this ask is delivering its end: print nothing) and
//! 503 `{"state":"restarting","id":ID}` (post the same body again). A hook stops posting before its own limit (about 86300 s,
//! so "up to 24 hours" on the page) and shows the selector.
//!
//! 1. The PreToolUse hook of `AskUserQuestion` posts `{session_id, tool_use_id, questions}` to `POST /api/voice-question/ask` (this PC
//!    only). With the switch "Answer by voice" off (`connector/voiceq.json`; on until the user turns it off), or with neither
//!    a call that hears questions (`voice_call_url`) nor a recently used phone connector, the answer is `{"state":"off"}` at once. Otherwise the
//!    request is held (for voice only: up to [`Held::wait`]) while the question is listed in the status' `questions.open` with `id` and `voice_until`.
//! 2. `POST /api/voice-question/<id>/answer` checks the answers against the question's options and releases the held request.
//!    An answer given by voice writes the Map's voice line first.
//! 3. The same route answers a local agent's open question (`job agent`, no hook holds it): the answer goes into its inbox as an
//!    answer to that question's id, the only thing that answers it. The page sends the session with it, since two local sessions may
//!    use the same id. The page only: voice may not. A process of the same user could
//!    forge the request or the inbox line; that is out of scope. Such a question is marked `local` in `questions.open` (the page draws
//!    answer buttons for it) and also takes a typed answer that is no option (AskUserQuestion's `Other`).
//! 4. `GET /api/voice-question/next?wait=N&after=T` ([`next`]) answers 200 `{"open": [the status' held entries]}` once a question
//!    that waits for its answer was asked after `after`, else 204 after `wait` seconds. At most [`WAITERS_MAX`] requests wait at
//!    once, each on its connection's own thread, asleep on the condition variable an ask signals; the next one is refused with 429.
//! 5. A stopping server (`stop`) answers each held ask 503 `{"state":"restarting","id":...}` with `Retry-After`, after writing it
//!    its id to `held_asks.json` in the state folder, and `next` 204. An ask between two requests is written there too, with an
//!    answer or release not yet taken; a tap waiting for one is told `{"ok":true,"kept":true}`. The new server neither lists such
//!    a question nor takes an answer to it until the same tool use asks again; it then has its old id and hold, so the page shows
//!    one card.

use super::connector::{answer, ask_holds, tap_switch};
use super::http::{Out, Req};
use super::routes::{actor, read_body, PAGE_ACTOR};
use super::stop::restarting_reply;
use super::voice_act::{id_ok, log_run, new_id};
use super::{nudge, App};
use crate::agents::provider;
use crate::agents::status::{agent_title, open_questions};
use crate::agents::text::ASKED;
use crate::core::state::{write_atomic, Mode};
use crate::core::tap_only::needs_tap;
use crate::core::when;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a held ask looks at the clock and whether its caller is still there.
const SLICE: Duration = Duration::from_millis(200);
/// How long a finished tap-held ask stays listed for the page.
const KEEP_S: f64 = 120.0;
/// How long [`Past`] is kept: longer than any session stays on one unanswered question.
const PAST_KEEP_S: f64 = 86_400.0;
/// How long a tap waits to learn whether its answer reached the waiting request.
const OUTCOME_WAIT: Duration = Duration::from_secs(40);
/// How long an ask held for a tap stays answerable after its request ended, waiting for the hook's next one.
pub const GRACE_S: f64 = 90.0;
const REACHED_NOBODY: &str = "the session's request is gone: the answer reached nobody";
/// The line the hook adds to the session's context for an answer the page gave. Any program on this PC can post the same
/// request, so it does not say who did.
const PAGE_CONTEXT: &str = "Answered through the dashboard page, not in the Claude app.";

pub const ASK_PATH: &str = "/api/voice-question/ask";
pub const ANSWER_ROUTE: &str = "/api/voice-question/<id>/answer";
pub const NEXT_PATH: &str = "/api/voice-question/next";
/// The longest `wait` of [`next`], in seconds.
const NEXT_WAIT_MAX_S: u8 = 50;
/// How many [`next`] requests may wait at once.
const WAITERS_MAX: usize = 8;
/// How long an ask is held for the voice answer.
const WAIT_S: u64 = 120;
// room for several typed answers of FREE_TEXT_MAX characters, escaped in JSON
const ANSWER_BODY_MAX: usize = 65536;
/// The longest typed answer to a local agent's question, in characters.
const FREE_TEXT_MAX: usize = 2000;

/// Who gave an answer.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Page,
    Voice,
}

impl Via {
    pub fn name(self) -> &'static str {
        match self {
            Via::Page => "page",
            Via::Voice => "voice",
        }
    }
}

/// Why a hold ended with no answer.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Lapse {
    Timeout,
    Released,
}

/// What became of an ask whose transcript may still show it unanswered (`Lapsed`: tap-held asks only), by (session, tool use).
enum Past {
    /// The session's request took this answer.
    Took { answer: String },
    Lapsed(Lapse),
}

type AskKey = (String, String);

/// How a finished ask ended.
enum End {
    /// The waiting request took the answer.
    Sent { answer: String, via: Via },
    /// The waiting request was gone; `answer` is what was given to it, if anything was.
    Nobody { answer: Option<String> },
}

enum Phase {
    Waiting,
    /// `typed`: the questions whose answer is no option, which only the page may give.
    Answered { answers: Map<String, Value>, via: Via, typed: Vec<String> },
    /// "Show it there now": the hold ends and the selector shows in the app.
    Released,
    Done { at: f64, end: End },
}

/// One request of the hook, numbered in the order the server took them.
#[derive(Clone, Copy, PartialEq)]
struct RequestNo(u64);

/// The hook's request, as its ask sees it.
#[derive(Clone, Copy)]
enum Request {
    /// This one waits.
    Waits(RequestNo),
    /// The last one was told at this time to post again. Only an ask held for a tap is ever here.
    Between { since: f64 },
}

struct Ask {
    session: String,
    tool_use_id: String,
    questions: Vec<Value>,
    asked: f64,
    /// When the waiting request's hold ends.
    until: f64,
    request: Request,
    /// Held by the tap switch: the page draws buttons for it and keeps it listed once finished.
    tap: bool,
    /// What the page may answer with.
    takes: Takes,
    phase: Phase,
}

impl Ask {
    /// Is it waiting for an answer that can still reach the session?
    fn answerable(&self, now: f64) -> bool {
        matches!(self.phase, Phase::Waiting)
            && match self.request {
                Request::Waits(_) => self.tap || self.until > now,
                Request::Between { since } => now - since <= GRACE_S,
            }
    }

    /// The status' `voice_until`: it stays answerable at least until then.
    fn answerable_until(&self) -> f64 {
        match self.request {
            Request::Waits(_) if self.tap => self.until + GRACE_S,
            Request::Waits(_) => self.until,
            Request::Between { since } => since + GRACE_S,
        }
    }

    /// The labels of `answers`, in the order of the questions.
    fn chosen(&self, answers: &Map<String, Value>) -> String {
        self.questions.iter().filter_map(|q| answers.get(text_of(q, "question")?)?.as_str()).collect::<Vec<_>>().join("; ")
    }
}

/// Where the ids of the asks held at a stop are kept, in the state folder.
const HELD_FILE: &str = "held_asks.json";

/// An ask a stop cut off: only what a repost needs to get its old id and hold back. It is never listed and takes no answer.
#[derive(Serialize, Deserialize)]
struct Carried {
    id: String,
    session: String,
    tool_use_id: String,
    questions: Vec<Value>,
    asked: f64,
    until: f64,
    /// Kept until then if that is after `until`: the grace for the hook to post again. A file of an older server has none.
    #[serde(default)]
    expires: f64,
    #[serde(default)]
    kept: Kept,
}

/// What an ask cut off by a stop still has to tell its next request. A file of an older server holds only waiting asks.
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Kept {
    #[default]
    Waiting,
    Answered { answers: Map<String, Value>, via: Via, typed: Vec<String> },
    Released,
}

impl Carried {
    fn of(id: String, a: Ask, now: f64) -> Carried {
        let kept = match a.phase {
            Phase::Answered { answers, via, typed } => Kept::Answered { answers, via, typed },
            Phase::Released => Kept::Released,
            Phase::Waiting | Phase::Done { .. } => Kept::Waiting, // a finished ask is never carried (both callers)
        };
        let expires = if a.tap { now + GRACE_S } else { a.until };
        Carried { id, session: a.session, tool_use_id: a.tool_use_id, questions: a.questions, asked: a.asked, until: a.until, expires, kept }
    }
}

/// The request that waits for an ask's answer: the hook's connection.
pub trait Caller {
    /// Has it gone away?
    fn gone(&mut self) -> bool;
    /// Writes the reply; an error means it was not taken.
    fn deliver(&mut self, out: Out) -> std::io::Result<()>;
}

/// A caller inside this process, which cannot go away: it keeps the reply.
#[derive(Default)]
pub struct Captured(pub Option<Out>);

impl Caller for Captured {
    fn gone(&mut self) -> bool {
        false
    }
    fn deliver(&mut self, out: Out) -> std::io::Result<()> {
        self.0 = Some(out);
        Ok(())
    }
}

/// The asks now held, by id.
pub struct Held {
    /// How long an ask is held for voice (shortened in tests).
    pub wait: Duration,
    /// How long one request of an ask held for a tap waits (config key `tap_hold`).
    pub tap_wait: Duration,
    /// The time the hold is measured by, in seconds since 1970 (tests set their own).
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    asks: Mutex<HashMap<String, Ask>>,
    changed: Condvar,
    /// What became of finished asks, with when; taken after `asks` where both locks are held.
    past: Mutex<HashMap<AskKey, (f64, Past)>>,
    /// The asks a stop cut off, this server's or the last one's, until reposted.
    carried: Mutex<Vec<Carried>>,
    /// [`HELD_FILE`]'s path, set by [`Held::load`]; none in a server that is never stopped (tests).
    file: std::sync::OnceLock<PathBuf>,
    /// How many [`next`] requests now wait.
    waiters: AtomicUsize,
    /// The requests of the hook taken so far.
    requests: AtomicU64,
}

impl Held {
    pub fn new(tap_wait: Duration) -> Held {
        Held { wait: Duration::from_secs(WAIT_S), tap_wait, clock: Arc::new(when::now), asks: Mutex::default(), changed: Condvar::new(), past: Mutex::default(), carried: Default::default(), file: Default::default(), waiters: AtomicUsize::new(0), requests: AtomicU64::new(0) }
    }

    /// Reads the ids the last server left, and remembers where to leave this one's. A file that cannot be read costs only the
    /// old ids (a repost gets a new one), so the server starts without it.
    pub fn load(&self, state: &Path) {
        let path = state.join(HELD_FILE);
        let read = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice::<Vec<Carried>>(&b).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.to_string()),
        };
        match read {
            Ok(c) => *self.carried.lock().expect("carried lock") = c,
            // fallback: a lost file means new ids for reposted questions; logged and counted
            Err(e) => {
                crate::core::fallback::used("held questions", format!("{}: {e}", path.display()), "none: a reposted question gets a new id");
            }
        }
        self.file.set(path).expect("the held questions are loaded once, at the start of the server");
    }

    /// Keeps a cut-off ask and writes the file.
    fn carry(&self, ask: Carried) -> Result<(), String> {
        let mut carried = self.carried.lock().expect("carried lock");
        carried.push(ask);
        self.save(&carried)
    }

    /// The cut-off ask that this repost is, if its hold has not ended.
    fn take_back(&self, session: &str, tool_use_id: &str, questions: &[Value]) -> Option<Carried> {
        let now = (self.clock)();
        let mut carried = self.carried.lock().expect("carried lock");
        carried.retain(|c| c.until.max(c.expires) > now);
        let i = carried.iter().position(|c| c.session == session && c.tool_use_id == tool_use_id && c.questions == questions)?;
        let found = carried.swap_remove(i);
        if let Err(e) = self.save(&carried) {
            // the file still lists it; the request now holds it, and the next stop writes the file again
            eprintln!("job serve: {e}");
        }
        Some(found)
    }

    /// Called with the `carried` lock held.
    fn save(&self, carried: &[Carried]) -> Result<(), String> {
        let Some(path) = self.file.get() else { return Err("this server keeps no held questions over a restart".into()) };
        let bytes = serde_json::to_vec(carried).map_err(|e| format!("cannot write the held questions: {e}"))?;
        write_atomic(path, &bytes, Mode::Secret).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Called once the server is stopping: writes the asks that are between two requests, which no request will write, and wakes
    /// the held requests, so that they see the server stopping.
    pub fn stop(&self) {
        let mut asks = self.asks.lock().expect("voice question lock");
        let now = (self.clock)();
        let between: Vec<String> = asks.iter().filter(|(_, a)| matches!(a.request, Request::Between { .. }) && !matches!(a.phase, Phase::Done { .. })).map(|(id, _)| id.clone()).collect();
        for id in between {
            let a = asks.remove(&id).expect("just listed");
            if let Err(e) = self.carry(Carried::of(id.clone(), a, now)) {
                eprintln!("job serve: stop: question {id} is lost: {e}");
            }
        }
        self.changed.notify_all();
    }

    /// Drops the finished asks that have been listed long enough, and ends those whose hook has not posted again in time.
    fn purge(&self, asks: &mut HashMap<String, Ask>, now: f64) {
        asks.retain(|_, a| {
            if let Phase::Done { at, .. } = a.phase {
                return now - at <= KEEP_S;
            }
            let Request::Between { since } = a.request else { return true };
            if now - since <= GRACE_S {
                return true;
            }
            match &a.phase {
                Phase::Answered { answers, .. } => {
                    let answer = Some(a.chosen(answers));
                    a.phase = Phase::Done { at: now, end: End::Nobody { answer } };
                    true
                }
                Phase::Waiting => {
                    self.remember(a, since + GRACE_S, Past::Lapsed(Lapse::Timeout));
                    false
                }
                Phase::Released | Phase::Done { .. } => false, // remembered when it was released
            }
        });
    }

    /// Remembers what became of an ask.
    fn remember(&self, ask: &Ask, now: f64, what: Past) {
        let mut past = self.past.lock().expect("past lock");
        past.retain(|_, (at, _)| now - *at <= PAST_KEEP_S);
        past.insert((ask.session.clone(), ask.tool_use_id.clone()), (now, what));
    }

    /// Differs whenever the held questions of the status may: an ask or what became of one came, moved on or went. A build of the
    /// status is not reused across a change of it.
    pub fn stamp(&self) -> u64 {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let h = BuildHasherDefault::<DefaultHasher>::default();
        let mut asks = self.asks.lock().expect("voice question lock");
        self.purge(&mut asks, (self.clock)());
        // the hook's requests are counted so that an ask that came and went leaves another stamp than before it
        let requests = self.requests.load(Ordering::SeqCst);
        // summed, so the order a map lists its entries in does not count
        let held = asks.iter().fold(h.hash_one(requests), |n, (id, a)| n.wrapping_add(h.hash_one((id, a.until.to_bits(), std::mem::discriminant(&a.phase), std::mem::discriminant(&a.request)))));
        let past = self.past.lock().expect("past lock");
        past.iter().fold(held, |n, (key, (at, what))| n.wrapping_add(h.hash_one((key, at.to_bits(), std::mem::discriminant(what)))))
    }

    /// How many [`next`] requests now wait.
    pub fn waiting(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }

    /// A place among the waiting requests, or None when all [`WAITERS_MAX`] are taken. Called with the `asks` lock held, so no
    /// two requests take the last place.
    fn place(&self) -> Option<Place<'_>> {
        if self.waiters.load(Ordering::SeqCst) >= WAITERS_MAX {
            return None;
        }
        self.waiters.fetch_add(1, Ordering::SeqCst);
        Some(Place(&self.waiters))
    }
}

/// One waiting request's place, given back when dropped.
struct Place<'a>(&'a AtomicUsize);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The body size of the answer route.
pub fn body_limit(path: &str) -> Option<usize> {
    let rest = path.strip_prefix("/api/voice-question/")?;
    (rest.ends_with("/answer") || rest.ends_with("/release")).then_some(ANSWER_BODY_MAX)
}

fn no(code: u16, why: &str) -> Out {
    answer(code, json!({"ok": false, "why": why}))
}

fn label_of(option: &Value) -> Option<&str> {
    option.as_str().or_else(|| option.get("label").and_then(Value::as_str))
}

fn text_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// A question the answer route can check: its text, and at least one option, each with a label.
fn question_ok(q: &Value) -> bool {
    text_of(q, "question").is_some() && q.get("options").and_then(Value::as_array).is_some_and(|o| !o.is_empty() && o.iter().all(|o| label_of(o).is_some()))
}

/// What the ask's body and the switches say: the reply to give at once, or the new ask.
fn accept(app: &Arc<App>, req: &Req) -> Result<(String, Accepted), Out> {
    let p: Value = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(_) => return Err(no(400, "bad json")), // fallback: a body that is not JSON is refused with 400, never read as something else
    };
    let state = app.ctx.state.dir();
    let held_for_voice = ask_holds(state, app.ctx.cfg.voice_call_url.as_deref(), when::now()).map_err(|e| no(500, &e))?;
    let tap = tap_switch(state).map_err(|e| no(500, &e))?;
    if !held_for_voice && !tap {
        return Err(answer(200, json!({"state": "off"})));
    }
    let (Some(session), Some(tool_use_id), Some(questions)) = (text_of(&p, "session_id"), text_of(&p, "tool_use_id"), p.get("questions").and_then(Value::as_array)) else {
        return Err(no(400, "send session_id, tool_use_id and questions"));
    };
    if questions.is_empty() || !questions.iter().all(question_ok) {
        return Err(no(400, "each question needs its text and options with labels"));
    }
    let id = new_id().map_err(|e| no(500, &e))?;
    let held = &app.voice_q;
    let hold = if tap { held.tap_wait } else { held.wait };
    let takes = match p.get("other") {
        None | Some(Value::Bool(false)) => Takes::Options,
        Some(Value::Bool(true)) => Takes::FreeText,
        Some(_) => return Err(no(400, "`other` must be true or false")),
    };
    Ok((id, Accepted { session: session.into(), tool_use_id: tool_use_id.into(), questions: questions.clone(), hold, tap, takes }))
}

/// An ask that passed the checks, not yet held.
struct Accepted {
    session: String,
    tool_use_id: String,
    questions: Vec<Value>,
    hold: Duration,
    tap: bool,
    takes: Takes,
}

/// The hook's request: holds it until an answer, "Show it there now", the end of its hold or the caller's going away. The
/// request has passed the local checks (`routes`). The error is that of writing a reply.
pub fn ask(app: &Arc<App>, req: &Req, caller: &mut dyn Caller) -> std::io::Result<()> {
    let (new_id, new) = match accept(app, req) {
        Ok(x) => x,
        Err(out) => return caller.deliver(out),
    };
    let held = &app.voice_q;
    let me = RequestNo(held.requests.fetch_add(1, Ordering::SeqCst));
    let mut asks = held.asks.lock().expect("voice question lock");
    let asked = (held.clock)();
    let Accepted { session, tool_use_id, questions, hold, tap, takes } = new;
    held.purge(&mut asks, asked);
    let until = asked + hold.as_secs_f64();
    let same_use = |a: &Ask| a.session == session && a.tool_use_id == tool_use_id && !matches!(a.phase, Phase::Done { .. });
    // the hook posting again joins its ask; only an ask held for a tap is renewed
    let renewed = asks.iter().find(|(_, a)| tap && a.tap && same_use(a) && a.questions == questions).map(|(id, _)| id.clone());
    let id = match renewed {
        Some(id) => {
            let a = asks.get_mut(&id).expect("just found");
            if matches!(a.request, Request::Waits(_)) && !matches!(a.phase, Phase::Waiting) {
                // the request before this one is writing the end of the ask
                drop(asks);
                return caller.deliver(answer(200, json!({"state": "superseded", "ask": id})));
            }
            (a.request, a.until, a.takes) = (Request::Waits(me), until, takes);
            id
        }
        None => {
            // a tool use asked anew replaces what it asked before and no request waits for
            asks.retain(|_, a| !(same_use(a) && matches!(a.request, Request::Between { .. })));
            let mut id = new_id;
            let mut new = Ask { session: session.clone(), tool_use_id: tool_use_id.clone(), questions, asked, until, request: Request::Waits(me), tap, takes, phase: Phase::Waiting };
            // the same tool use asking again after a restart takes back its id and hold, so the page shows one card
            if let Some(old) = held.take_back(&new.session, &new.tool_use_id, &new.questions) {
                id = old.id;
                new.asked = old.asked;
                if old.until > asked {
                    new.until = old.until;
                }
                new.phase = match old.kept {
                    Kept::Waiting => Phase::Waiting,
                    Kept::Answered { answers, via, typed } => Phase::Answered { answers, via, typed },
                    Kept::Released => Phase::Released,
                };
            }
            // a tool use asked again replaces its finished entry
            asks.retain(|_, a| !(a.session == new.session && a.tool_use_id == new.tool_use_id && matches!(a.phase, Phase::Done { .. })));
            asks.insert(id.clone(), new);
            id
        }
    };
    held.past.lock().expect("past lock").remove(&(session, tool_use_id));
    held.changed.notify_all(); // the requests in `next`
    app.wake();
    loop {
        let Some(a) = asks.get_mut(&id).filter(|a| matches!(a.request, Request::Waits(n) if n == me)) else {
            drop(asks);
            return caller.deliver(answer(200, json!({"state": "superseded", "ask": id})));
        };
        if !matches!(a.phase, Phase::Waiting) {
            break;
        }
        if caller.gone() {
            a.phase = Phase::Done { at: (held.clock)(), end: End::Nobody { answer: None } };
            held.changed.notify_all();
            drop(asks);
            app.wake();
            return Ok(());
        }
        if app.stop.stopping() {
            // no longer listed or answerable; written before the asker is told its id is kept
            let a = asks.remove(&id).expect("held");
            drop(asks);
            app.stop.hand_back();
            let kept = held.carry(Carried::of(id.clone(), a, (held.clock)()));
            return caller.deliver(match kept {
                Ok(()) => restarting_reply(Some(&id)),
                Err(e) => {
                    eprintln!("job serve: stop: the id of question {id} is lost: {e}");
                    restarting_reply(None)
                }
            });
        }
        let now = (held.clock)();
        if now >= a.until {
            if !a.tap {
                asks.remove(&id);
                drop(asks);
                app.wake();
                return caller.deliver(answer(200, json!({"state": "timeout"})));
            }
            // marked before the reply is written, so the hook's next request finds it so
            a.request = Request::Between { since: now };
            drop(asks);
            app.wake();
            let sent = caller.deliver(answer(200, json!({"state": "held", "ask": id})));
            // fallback: a reply that could not be written ends the ask as reaching nobody; the error is returned
            if sent.is_err() {
                // the hook never heard that it should post again
                let mut asks = held.asks.lock().expect("voice question lock");
                if let Some(a) = asks.get_mut(&id).filter(|a| matches!(a.request, Request::Between { since } if since == now)) {
                    let answer = match &a.phase {
                        Phase::Answered { answers, .. } => Some(a.chosen(answers)),
                        _ => None,
                    };
                    a.phase = Phase::Done { at: (held.clock)(), end: End::Nobody { answer } };
                }
                held.changed.notify_all();
                drop(asks);
                app.wake();
            }
            return sent;
        }
        asks = held.changed.wait_timeout(asks, SLICE).expect("voice question lock").0;
    }
    let a = &asks[&id];
    let Phase::Answered { answers, via, typed } = &a.phase else {
        let a = asks.remove(&id).expect("held"); // only "Show it there now" leaves the loop unanswered
        held.remember(&a, (held.clock)(), Past::Lapsed(Lapse::Released));
        drop(asks);
        app.wake();
        return caller.deliver(answer(200, json!({"state": "released"})));
    };
    let (answers, via, typed) = (answers.clone(), *via, typed.clone());
    let chosen = a.chosen(&answers);
    let page_tap = via == Via::Page && a.tap;
    let line = page_tap.then(|| title(app, a, &answers));
    drop(asks); // the phase stays `Answered`, which nothing else changes, while the reply is written
    // `source` and `typed` are the server's own: the route the answer arrived on, and its check of the answer against the options
    let mut reply = json!({"state": "answered", "answers": answers, "source": via.name(), "typed": typed});
    if page_tap {
        reply["additionalContext"] = json!(PAGE_CONTEXT);
    }
    let sent = if caller.gone() { Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)) } else { caller.deliver(answer(200, reply)) };
    let now = (held.clock)();
    if let (Ok(()), Some(line)) = (&sent, &line) {
        // the answer is already with the session, so a failed write can only be said
        if let Err(e) = log_run(app, line, ASK_PATH, &Map::new(), Via::Page, now) {
            eprintln!("job serve: the Map line of an answer the session took could not be written: {e}");
        }
    }
    let end = match &sent {
        Ok(()) => End::Sent { answer: chosen, via },
        // fallback: a reply that could not be written reached nobody, which the page and the tap are told; the error is returned
        Err(_) => End::Nobody { answer: Some(chosen) },
    };
    {
        let mut asks = held.asks.lock().expect("voice question lock");
        let a = asks.get_mut(&id).expect("an answered ask stays until it is done");
        if let End::Sent { answer, .. } = &end {
            held.remember(a, now, Past::Took { answer: answer.clone() });
        }
        a.phase = Phase::Done { at: now, end };
    }
    held.changed.notify_all();
    app.wake();
    sent
}

/// Is `value` one or more of the labels, each at most once, joined by ", "? (A label may itself hold ", ".)
fn joined_from(value: &str, labels: &[&str]) -> bool {
    labels.iter().enumerate().any(|(i, l)| {
        value == *l
            || value.strip_prefix(l).and_then(|rest| rest.strip_prefix(", ")).is_some_and(|rest| {
                let mut others = labels.to_vec();
                others.remove(i);
                joined_from(rest, &others)
            })
    })
}

/// What an answer may be: made of the question's options, or (a local agent's question) any typed text.
#[derive(Clone, Copy, PartialEq)]
enum Takes {
    Options,
    FreeText,
}

/// Every question has exactly one answer, and each answer is what `takes` allows; else why not. Returns the questions whose
/// answer is typed (no option).
fn check(questions: &[Value], answers: &Map<String, Value>, takes: Takes) -> Result<Vec<String>, String> {
    let mut typed = vec![];
    let texts: Vec<&str> = questions.iter().filter_map(|q| text_of(q, "question")).collect();
    if let Some(k) = answers.keys().find(|k| !texts.contains(&k.as_str())) {
        return Err(format!("no question {k:?} was asked"));
    }
    for (q, text) in questions.iter().zip(&texts) {
        let Some(v) = answers.get(*text) else { return Err(format!("the question {text:?} has no answer")) };
        let Some(v) = v.as_str() else { return Err(format!("the answer to {text:?} must be a text")) };
        let labels: Vec<&str> = q["options"].as_array().into_iter().flatten().filter_map(label_of).collect(); // fallback: `question_ok` let in only questions with a list of options
        let multi = q.get("multiSelect").and_then(Value::as_bool) == Some(true);
        if labels.contains(&v) || multi && joined_from(v, &labels) {
            continue;
        }
        match takes {
            Takes::Options => return Err(format!("{v:?} is not an option of {text:?}")),
            Takes::FreeText if v.trim().is_empty() => return Err(format!("the answer to {text:?} is empty")),
            Takes::FreeText if v.chars().count() > FREE_TEXT_MAX => return Err(format!("the answer to {text:?} is over {FREE_TEXT_MAX} characters")),
            Takes::FreeText if v.chars().any(char::is_control) => return Err(format!("the answer to {text:?} holds a control character")),
            Takes::FreeText => typed.push(text.to_string()),
        }
    }
    Ok(typed)
}

/// Every text a question shows: itself, its header, and each option's label and description. (An answer is made of the labels.)
fn texts_of(questions: &[Value]) -> Vec<&str> {
    let mut out = vec![];
    for q in questions {
        out.extend(["question", "header"].iter().filter_map(|k| text_of(q, k)));
        for o in q["options"].as_array().into_iter().flatten() { // fallback: `question_ok` let in only questions with a list of options
            out.extend(label_of(o));
            out.extend(text_of(o, "description"));
        }
    }
    out
}

/// The session's name as the status shows it; a session the last sample does not list is named by its id.
fn name_of(agents: &[Value], session: &str) -> String {
    match agents.iter().find(|a| a["id"].as_str() == Some(session)) {
        Some(a) => agent_title(a),
        None => format!("session {}", session.chars().take(8).collect::<String>()),
    }
}

fn sampled_agents(app: &App) -> Vec<Value> {
    match app.latest() {
        Some(Ok(s)) => s.v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(), // fallback: no agents block means no sessions, so names come from the ids
        _ => vec![], // fallback: before the first sample, or after a failed one, sessions are named by their ids
    }
}

/// The Map line of a voice answer: the session, then each question's header (else its text) and the chosen label.
fn title(app: &App, ask: &Ask, answers: &Map<String, Value>) -> String {
    let parts: Vec<String> = ask
        .questions
        .iter()
        .filter_map(|q| {
            let text = text_of(q, "question")?;
            let head = text_of(q, "header").unwrap_or(text); // fallback: a question with no header is named by its text
            Some(format!("{head}: {}", answers.get(text)?.as_str()?))
        })
        .collect();
    format!("answer to {}, {}", name_of(&sampled_agents(app), &ask.session), parts.join("; "))
}

/// `POST /api/voice-question/<id>/answer`, or None for another path.
pub fn answer_route(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    let id = path.strip_prefix("/api/voice-question/")?.strip_suffix("/answer")?;
    Some(give(app, req, id))
}

fn give(app: &Arc<App>, req: &Req, id: &str) -> Out {
    let body = match read_body(req, ANSWER_BODY_MAX) {
        Ok(b) => b,
        Err((c, why)) => return no(c, why),
    };
    let held = &app.voice_q;
    let mut asks = held.asks.lock().expect("voice question lock");
    let now = (held.clock)();
    held.purge(&mut asks, now);
    let found = asks.get_mut(id).filter(|_| id_ok(id));
    if found.as_ref().is_some_and(|a| matches!(a.phase, Phase::Done { end: End::Nobody { .. }, .. })) {
        return no(410, REACHED_NOBODY);
    }
    let Some(ask) = found.filter(|a| a.answerable(now)) else {
        drop(asks);
        return give_local(app, req, id, &body, when::now());
    };
    let Some(answers) = body.get("answers").and_then(Value::as_object) else { return no(422, "send {\"answers\": {question: label}}") };
    let via = if actor(req) == PAGE_ACTOR { Via::Page } else { Via::Voice };
    // a typed answer is the page's only: voice answers with an option
    let takes = if via == Via::Page { ask.takes } else { Takes::Options };
    let typed = match check(&ask.questions, answers, takes) {
        Ok(t) => t,
        Err(why) => return no(422, &why),
    };
    // with `voice_acts_need_tap` the ask stays held for the tap; else the spoken yes answers it and the Map line marks it
    let cannot_be_undone = via == Via::Voice && needs_tap(&texts_of(&ask.questions));
    if cannot_be_undone && app.ctx.cfg.voice_acts_need_tap {
        return no(409, "this question needs a tap in the app: it names something hard to undo, so voice may not answer it");
    }
    // written before the held request is released, so a failed write gives the session no answer
    if via == Via::Voice {
        let mark = if cannot_be_undone { " (cannot be undone)" } else { "" };
        if let Err(e) = log_run(app, &format!("{}{mark}", title(app, ask, answers)), &req.path(), &Map::new(), via, now) {
            return no(500, &e);
        }
    }
    ask.phase = Phase::Answered { answers: answers.clone(), via, typed };
    held.changed.notify_all();
    // "sent" is said only once the waiting request has taken the answer
    let from = Instant::now();
    loop {
        asks = held.changed.wait_timeout(asks, SLICE).expect("voice question lock").0;
        held.purge(&mut asks, (held.clock)());
        let Some(a) = asks.get(id) else {
            // gone with no end: a stop wrote it down for the next server, or the session asked anew
            let kept = held.carried.lock().expect("carried lock").iter().any(|c| c.id == id);
            return if kept { answer(200, json!({"ok": true, "kept": true})) } else { no(410, REACHED_NOBODY) };
        };
        match &a.phase {
            Phase::Done { end: End::Sent { .. }, .. } => return answer(200, json!({"ok": true})),
            Phase::Done { end: End::Nobody { .. }, .. } => return no(410, REACHED_NOBODY),
            _ => {}
        }
        // between two requests the grace decides, by the clock; the limit here only guards against a clock that stands still
        let limit = match a.request {
            Request::Waits(_) => OUTCOME_WAIT,
            Request::Between { .. } => OUTCOME_WAIT + Duration::from_secs_f64(GRACE_S),
        };
        if from.elapsed() >= limit {
            return no(500, "cannot tell whether the answer reached the session");
        }
    }
}

/// `POST /api/voice-question/<id>/release`, the page's "Show it there now", or None for another path.
pub fn release_route(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    let id = path.strip_prefix("/api/voice-question/")?.strip_suffix("/release")?;
    if actor(req) != PAGE_ACTOR {
        return Some(no(403, "only the dashboard page ends a hold"));
    }
    let held = &app.voice_q;
    let mut asks = held.asks.lock().expect("voice question lock");
    let now = (held.clock)();
    held.purge(&mut asks, now);
    let Some(a) = asks.get_mut(id).filter(|a| id_ok(id) && a.tap && a.answerable(now)) else { return Some(no(404, NO_QUESTION)) };
    a.phase = Phase::Released;
    held.remember(a, now, Past::Lapsed(Lapse::Released)); // said at once, though the hook may hear it only with its next request
    held.changed.notify_all();
    Some(answer(200, json!({"ok": true})))
}

const NO_QUESTION: &str = "no such question waits (unknown, answered or expired)";
/// A Claude question that is still open but no longer held: only a tap in the app answers it.
pub const LAPSED: &str = "this question is still open, but its voice window has passed (no voice_until, or voice_until is past): the user answers it with a tap in the app";

/// The answer to a local agent's open question.
fn give_local(app: &Arc<App>, req: &Req, id: &str, body: &Map<String, Value>, now: f64) -> Out {
    let agents = match nudge::agents_of(app) {
        Ok(a) => a,
        Err(e) => return no(500, &e),
    };
    let home = provider::local_home(app.ctx.state.dir());
    let open = open_questions(&agents);
    let same_id: Vec<&Value> = open.iter().filter(|q| q["id"].as_str() == Some(id)).collect();
    if same_id.is_empty() {
        return no(404, NO_QUESTION);
    }
    let is_local = |q: &&Value| q["session"].as_str().is_some_and(|s| provider::is_local(&home, s));
    let Some(&first_local) = same_id.iter().find(|q| is_local(q)) else {
        // a Claude question listed by its tool use id: no hook holds it (its voice_until passed, or it was never held)
        return no(409, LAPSED);
    };
    // a model may reuse its tool call ids, so the page names the session too; voice may answer none of these and is refused below
    let q = if actor(req) == PAGE_ACTOR {
        let Some(session) = body.get("session").and_then(Value::as_str) else { return no(422, "send the question's session with the answer") };
        let Some(&q) = same_id.iter().find(|q| is_local(q) && q["session"].as_str() == Some(session)) else { return no(404, "that session has no such question waiting") };
        q
    } else {
        first_local
    };
    let Some(answers) = body.get("answers").and_then(Value::as_object) else { return no(422, "send {\"answers\": {question: label}}") };
    let Some(questions) = q["questions"].as_array() else { return no(500, "the open question has no list of questions") };
    if let Err(why) = check(questions, answers, Takes::FreeText) {
        return no(422, &why);
    }
    if actor(req) != PAGE_ACTOR {
        return no(409, "a local agent's question is answered in the app only");
    }
    let text = questions.iter().filter_map(|x| answers.get(text_of(x, "question")?)?.as_str()).collect::<Vec<_>>().join("\n");
    let session = q["session"].as_str().expect("found by it");
    let kind = provider::Inbox::Answer { question: id };
    if let Err(e) = provider::deliver(&home, session, provider::DASHBOARD, kind, &text, now) {
        return no(500, &e.to_string());
    }
    app.wake();
    answer(200, json!({"ok": true}))
}

/// The question as the page draws it (`agents::text::ask_brief`'s shape), with nothing clipped: voice answers with these texts.
fn shaped(q: &Value) -> Value {
    let options: Vec<Value> = q["options"]
        .as_array()
        .into_iter()
        .flatten() // fallback: `question_ok` let in only questions with a list of options
        .filter_map(|o| Some(json!({"label": label_of(o)?, "description": text_of(o, "description").unwrap_or("")}))) // fallback: an option with no description has none
        .collect();
    json!({"question": q["question"], "header": text_of(q, "header").unwrap_or(""), "multi": q.get("multiSelect").and_then(Value::as_bool) == Some(true), "options": options}) // fallback: a question with no header has none
}

/// Adds the held asks to the status' open questions, each in place of the scanned entry of the same tool use, and marks the entries
/// of local sessions; returns the finished tap-held asks, which also take the scanned entry's place.
pub fn add_open(app: &App, open: &mut Vec<Value>, agents: &[Value]) -> Vec<Value> {
    let mut answered = vec![];
    let mut asks = app.voice_q.asks.lock().expect("voice question lock");
    app.voice_q.purge(&mut asks, (app.voice_q.clock)());
    for (id, a) in asks.iter() {
        let done = match &a.phase {
            Phase::Waiting | Phase::Answered { .. } => None,
            Phase::Done { at, end } if a.tap => Some(match end {
                End::Sent { answer, via } => json!({"state": "sent", "answer": answer, "via": via.name(), "t": at}),
                End::Nobody { answer } => json!({"state": "nobody", "answer": answer, "t": at}),
            }),
            Phase::Released | Phase::Done { .. } => continue,
        };
        open.retain(|e| !(e["session"].as_str() == Some(a.session.as_str()) && e["id"].as_str() == Some(a.tool_use_id.as_str())));
        match done {
            Some(d) => {
                let mut e = entry(id, a, agents);
                e["done"] = d;
                answered.push(e);
            }
            None => open.push(held_entry(id, a, agents)),
        }
    }
    drop(asks);
    let past = app.voice_q.past.lock().expect("past lock");
    // a scanned entry whose answer the session took is not open; one whose hold ended says so
    open.retain_mut(|e| {
        if e.get("voice_until").is_some() {
            return true;
        }
        let (Some(session), Some(id)) = (e["session"].as_str(), e["id"].as_str()) else { return true };
        match past.get(&(session.to_string(), id.to_string())) {
            Some((_, Past::Took { .. })) => false,
            Some((t, Past::Lapsed(why))) => {
                let (t, why) = (*t, *why);
                e["lapsed"] = json!({"why": why, "t": t});
                true
            }
            None => true,
        }
    });
    drop(past);
    finish_open(app, open);
    answered
}

/// Sessions whose every pending question has a tapped answer the session has taken but not yet written into its
/// transcript: they no longer need the user. Each gets `answered_tap` (the answers) and reads as busy. Returns how many.
pub fn mark_answered(app: &App, agents: &mut [Value]) -> usize {
    let past = app.voice_q.past.lock().expect("past lock");
    let mut marked = 0;
    for agent in agents {
        let Some(session) = agent["id"].as_str() else { continue };
        let pending: Vec<Option<&str>> = agent["asks"].as_array().into_iter().flatten().map(|x| x["id"].as_str()).collect(); // fallback: an agent with no asks list asks nothing
        let answers: Vec<&str> = pending
            .iter()
            .filter_map(|id| match past.get(&(session.to_string(), (*id)?.to_string())) {
                Some((_, Past::Took { answer })) => Some(answer.as_str()),
                _ => None,
            })
            .collect();
        if answers.is_empty() || answers.len() != pending.len() {
            continue;
        }
        let answers = answers.join("; ");
        for (key, value) in [("answered_tap", json!(answers)), ("needs_you", json!(false)), ("open_questions", json!(0)), ("asks", json!([])), ("status", json!("busy")), ("waiting_for", Value::Null)] {
            agent[key] = value;
        }
        // the transcript may not show the answer yet: no step still says it is asking
        for step in agent.get_mut("recent").and_then(Value::as_array_mut).into_iter().flatten() { // fallback: an agent with no list of recent steps has no step to reword
            if step["tool"] == "AskUserQuestion" && step["pending"] == true {
                step["pending"] = json!(false);
                step["phrase"] = json!(ASKED);
            }
        }
        if agent["activity"]["tool"] == "AskUserQuestion" && agent["activity"]["pending"] == true {
            agent["activity"]["pending"] = json!(false);
            agent["doing"] = json!(ASKED);
        }
        marked += 1;
    }
    marked
}

/// What the status says of one ask.
fn entry(id: &str, a: &Ask, agents: &[Value]) -> Value {
    let url = agents.iter().find(|x| x["id"].as_str() == Some(a.session.as_str())).and_then(|x| x.get("open_url")).cloned().unwrap_or(Value::Null); // fallback: a session with no link shows null, as the other entries
    let mut e = json!({"id": id, "session": a.session, "agent": name_of(agents, &a.session), "open_url": url, "t": a.asked,
                       "questions": a.questions.iter().map(shaped).collect::<Vec<_>>()});
    if a.tap {
        e["tap"] = json!(true);
        if a.takes == Takes::FreeText {
            e["other"] = json!(true);
        }
    }
    e
}

/// The entry of a held ask.
fn held_entry(id: &str, a: &Ask, agents: &[Value]) -> Value {
    let mut e = entry(id, a, agents);
    e["voice_until"] = json!(a.answerable_until());
    e
}

/// Marks the entries of local sessions and orders the list by ask time.
fn finish_open(app: &App, open: &mut [Value]) {
    // a local agent has no app: the page draws answer buttons for its questions
    let home = provider::local_home(app.ctx.state.dir());
    for e in open.iter_mut() {
        if e["session"].as_str().is_some_and(|s| provider::is_local(&home, s)) {
            e["local"] = json!(true);
        }
    }
    open.sort_by(|a, b| a["t"].as_f64().unwrap_or(0.0).total_cmp(&b["t"].as_f64().unwrap_or(0.0))); // fallback: a question always has a time
}

/// `wait` of [`next`]: whole seconds, at most [`NEXT_WAIT_MAX_S`].
#[derive(Clone, Copy)]
struct WaitSecs(u8);

/// `after` of [`next`]: seconds since 1970.
#[derive(Clone, Copy)]
struct After(f64);

fn next_params(req: &Req) -> Result<(WaitSecs, After), Out> {
    let wait = match req.param("wait") {
        None => WaitSecs(0),
        Some(s) => match s.parse::<u8>() {
            Ok(n) if n <= NEXT_WAIT_MAX_S => WaitSecs(n),
            _ => return Err(no(400, &format!("wait must be whole seconds from 0 to {NEXT_WAIT_MAX_S}, not {s:?}"))),
        },
    };
    let after = match req.param("after") {
        None => After(0.0),
        Some(s) => match s.parse::<f64>() {
            Ok(t) if t.is_finite() => After(t),
            _ => return Err(no(400, &format!("after must be a number of seconds since 1970, not {s:?}"))),
        },
    };
    Ok((wait, after))
}

/// `GET /api/voice-question/next`: replies as soon as a question that waits for its answer was asked after `after`, at the end of
/// `wait` with 204, and not at all once the caller has gone. The request has passed the status' checks (`routes`). The error is
/// that of writing the reply.
pub fn next(app: &Arc<App>, req: &Req, caller: &mut dyn Caller) -> std::io::Result<()> {
    let (WaitSecs(wait), After(after)) = match next_params(req) {
        Ok(x) => x,
        Err(out) => return caller.deliver(out),
    };
    let end = Instant::now() + Duration::from_secs(wait.into());
    let held = &app.voice_q;
    let mut place = None;
    let mut asks = held.asks.lock().expect("voice question lock");
    let out = loop {
        let now = (held.clock)();
        let waits = |a: &Ask| a.answerable(now);
        if asks.values().any(|a| waits(a) && a.asked > after) {
            let agents = sampled_agents(app);
            let mut open: Vec<Value> = asks.iter().filter(|(_, a)| waits(a)).map(|(id, a)| held_entry(id, a, &agents)).collect();
            finish_open(app, &mut open);
            break answer(200, json!({"open": open}));
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || app.stop.stopping() {
            break Out::new(204, "", "text/plain");
        }
        if place.is_none() {
            place = held.place();
            if place.is_none() {
                break no(429, &format!("{WAITERS_MAX} requests already wait for a question"));
            }
        } else if caller.gone() {
            return Ok(());
        }
        // an ask wakes this at once; the slice is only for seeing a caller that went away
        asks = held.changed.wait_timeout(asks, left.min(SLICE)).expect("voice question lock").0;
    };
    drop(asks);
    drop(place);
    caller.deliver(out)
}
