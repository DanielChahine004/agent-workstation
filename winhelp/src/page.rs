//! The one page (plan/figs/winhelp_mock_390.png without its VPN card and its planned-stop bar), its state answer and the record page.
//! Times go out as Unix seconds; the browser shows them in local time (HH:MM, with the date when it is not today). The text inside a
//! `<time>` is the UTC date and time, for a browser that runs no script.

use crate::record::Entry;
use crate::UnixSecs;

pub struct View<'a> {
    /// When Linux was seen to stop; None while it runs or before the first read.
    pub since: Option<UnixSecs>,
    /// Linux was already down when the helper came, so it stopped before `since` (review 4, 5).
    pub since_before: bool,
    /// A Start request is waiting for Linux to come up.
    pub starting: bool,
    /// Linux is up after a Start request and the helper is about to free the port: the page may say the dashboard's turn has come.
    pub handing_over: bool,
    pub port: u16,
    /// The last entries of the record, oldest first.
    pub entries: &'a [Entry],
}

pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

pub fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '<' || c == '>' => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// UTC date and time of a Unix time, "2000-02-29 00:00 UTC" (days to a calendar date by the civil-from-days method).
pub fn utc_text(t: UnixSecs) -> String {
    let (days, sod) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", sod / 3600, sod % 3600 / 60)
}

fn state_name(v: &View) -> &'static str {
    if v.handing_over {
        "handing-over"
    } else if v.starting {
        "starting"
    } else {
        "stopped"
    }
}

/// The state the page polls, and the mark it reloads on (a new record entry or a change of state).
pub fn state_json(v: &View) -> String {
    let mark = v.entries.last().map(|e| format!("{}-{}", e.at, e.kind.name()));
    format!(
        r#"{{"state":{},"handing_over":{},"since":{},"mark":{},"version":{}}}"#,
        json_str(state_name(v)),
        v.handing_over,
        v.since.map(|s| s.to_string()).unwrap_or_else(|| "null".into()), // fallback: null is JSON's word for no stop time seen yet
        mark.as_deref().map(json_str).unwrap_or_else(|| "null".into()),  // fallback: null is JSON's word for an empty record
        json_str(crate::VERSION)
    )
}

/// Colours and shapes of both pages. Light and dark follow the phone's setting.
const STYLE: &str = r#"
:root{color-scheme:light dark;--bg:#f1f2f6;--card:#fff;--ink:#14161c;--soft:#555b66;--line:#e3e5ea;--brown:#7a4a00;--btn:#e9ecf1;--err:#a3261d}
@media (prefers-color-scheme:dark){:root{--bg:#12141a;--card:#1b1e26;--ink:#e8eaf0;--soft:#9aa1ad;--line:#2b2f3a;--brown:#e0a050;--btn:#272b36;--err:#ff8a80}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.4 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;overflow-wrap:anywhere}
main{max-width:420px;margin:0 auto;padding:14px 16px 24px}
.top{font-size:13px;font-weight:600;color:var(--soft)}
h1{font-size:27px;margin:14px 0 4px;letter-spacing:-.01em}
.sub{margin:0 0 14px;color:var(--soft)}
.heard{margin:-6px 0 14px;font-size:13px;color:var(--soft)}
.lost .sub{color:var(--err)}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:16px}
.mono{font-family:ui-monospace,"Cascadia Mono",Consolas,monospace}
.when{display:flex;justify-content:space-between;align-items:flex-end;gap:12px;padding-bottom:12px;border-bottom:1px solid var(--line)}
.when small{display:block;font-size:13px;color:var(--soft)}
.when.unk{display:block}
.when.unk p{margin:0 0 8px;font-size:14px}
.when.unk #downfor{text-align:left}
.note{margin:8px 0 0;font-size:13px;color:var(--soft)}
.handed h1{font-size:21px}
.what{display:none;margin:0 0 4px;font-size:14px;color:var(--soft)}
.lost .what{display:block}
.lost .when,.lost .reclink{display:none}
.when b{font-size:17px}
.day{display:block;font-size:12px;font-weight:400;color:var(--soft)}
.rec{list-style:none;margin:0;padding:0}
.rec li{display:flex;gap:14px;padding:10px 0;border-bottom:1px solid var(--line);font-size:16px}
.rec time{flex:0 0 72px;font-size:13px;color:var(--soft);padding-top:2px}
.act{padding-top:14px}
button{display:block;width:100%;font:600 16px system-ui,-apple-system,"Segoe UI",sans-serif;padding:14px 16px;border-radius:10px;border:1px solid var(--line);background:var(--btn);color:var(--ink)}
button:disabled{opacity:.6}
.err{color:var(--err);font-size:14px;margin:10px 0 0}
footer{margin-top:14px;font-size:13px;color:var(--soft)}
footer p{margin:0}
.reclink{display:flex;align-items:center;min-height:44px;min-width:44px;color:var(--ink);font-weight:600}
footer .ver{font-size:11px;margin-top:6px}
.back{display:flex;align-items:center;min-height:44px;min-width:44px;font-weight:600;color:var(--ink)}
"#;

/// Shows each `<time data-t>` as HH:MM local time, with the date under it when it is not today. Both pages run it.
const TIMES_JS: &str = r##"
const $=(s)=>document.querySelector(s), body=document.body;
const hm=(t)=>new Date(t*1000).toLocaleTimeString([], {hour:"2-digit", minute:"2-digit", hourCycle:"h23"});
// HH:MM; with the date under it when it is not today. data-when: "today" adds " today" for today; "date" adds nothing; both add " on D Mon" for another day.
function stamp(e){ const t=+e.dataset.t, d=new Date(t*1000), other=d.toDateString() !== new Date().toDateString();
  const dm=d.toLocaleDateString([], {day:"numeric", month:"short"});
  e.textContent=hm(t);
  if (e.dataset.when) { if (other) e.textContent += " on " + dm; else if (e.dataset.when === "today") e.textContent += " today"; return; }
  if (other) { const s=document.createElement("span"); s.className="day"; s.textContent=dm; e.appendChild(s); } }
document.querySelectorAll("[data-t]").forEach(stamp);
"##;

const SCRIPT: &str = r##"
const NO_RETURN_S=120, HALF_MINUTE_S=30;
// askedAt: Start was taken. handedAt: the helper said "handing over" (Linux is up, the port is about to be freed): only that word starts the
// dashboard's wait. lostAt: polls after a start failed without it. heard: the last answer from the helper.
let askedAt=0, handedAt=0, lostAt=0, heard=Date.now();
function ago(){ if(handedAt) return; const s=+body.dataset.since; if(!s) return; const m=Math.floor(Math.max(0, Date.now()/1000-s)/60);
  const before = body.dataset.before === "1";
  // stop not seen by the helper: the time down is only known from the helper's start, so "at least", and nothing while under a minute
  $("#downfor").hidden = before && m < 1;
  $("#agol").textContent = before ? "down for at least" : "down for";
  $("#ago").textContent = m < 1 ? "under 1 min" : m < 60 ? m + " min" : Math.floor(m/60) + " h " + (m%60) + " min"; }
ago(); setInterval(ago, 15000);
function line(id, text){ const h=$(id); h.hidden=!text; h.textContent=text||""; }
function asked(){ if(!askedAt) askedAt=Date.now(); }
function starting(){ asked(); lostAt=0; body.classList.add("starting"); $("h1").textContent="Linux is starting";
  $(".sub").textContent="This page watches for its dashboard."; line("#heard", "");
  const b=$("#start"); b.disabled=true; b.textContent="Starting…"; }
// Polls after a start failed and the helper never said "handing over": its contact is lost, nothing more is known.
function lostContact(){ if(!lostAt) lostAt=Date.now(); body.classList.remove("starting");
  $("h1").textContent="Lost contact with the helper at " + hm(heard/1000) + "; Linux may still be starting";
  $(".sub").textContent="If this lasts, open Chrome Remote Desktop and check the PC.";
  line("#heard", "No answer from the helper since " + hm(heard/1000) + ".");
  const b=$("#start"); b.disabled = (Date.now()-lostAt) < NO_RETURN_S*1000; b.textContent = b.disabled ? "Starting…" : "Try again";
  if (!b.disabled) b.dataset.reload="1"; }
function addLine(at, text){ const li=document.createElement("li"), t=document.createElement("time"), s=document.createElement("span");
  t.className="mono"; t.dataset.t=at; t.textContent=at; s.textContent=text; li.append(t, s); $(".rec").append(li); stamp(t); }
// The helper said it is handing over: from now one count, and the wait for the dashboard has a limit.
function handover(){ if(handedAt) return; asked(); lostAt=0; handedAt=Date.now(); body.classList.remove("starting"); body.classList.add("handed");
  $("#downfor").hidden=true; addLine(handedAt/1000, "Linux is up; the helper let go of this address"); }
function waiting(){
  const secs=(Date.now()-handedAt)/1000, b=$("#start"), note=$("#note");
  line("#heard", "The dashboard hasn't answered since " + hm(handedAt/1000));
  if (secs < NO_RETURN_S) {
    const m=Math.floor(secs/60), s=Math.floor(secs%60);
    $("h1").textContent="Linux is running; waiting for its dashboard";
    $(".sub").textContent="This page opens the dashboard by itself when it answers" + (secs < HALF_MINUTE_S ? ", in about half a minute." : ".");
    line("#clock", "waiting " + m + ":" + String(s).padStart(2, "0") + " of 2:00");
    b.disabled=true; b.textContent="Waiting for the dashboard…"; note.hidden=true;
  } else {
    body.classList.add("lost"); line("#clock", "");
    $("h1").textContent="Linux is running but its dashboard hasn't answered for " + Math.floor(secs/60) + " min";
    $(".sub").textContent="This address now belongs to the dashboard; the helper page and its record are offline while Linux runs. To check the PC from your phone, open Chrome Remote Desktop and check whether the dashboard window or service is running on the PC.";
    b.disabled=false; b.textContent="Try the dashboard again";
    note.hidden=false; note.textContent="If it fails, your browser shows an error; that's expected while the dashboard is down.";
  } }
if (body.dataset.state === "starting") starting();
if (body.dataset.state === "handing-over") { starting(); handover(); waiting(); }
$("#start").addEventListener("click", async ()=>{
  if (handedAt || $("#start").dataset.reload) { location.reload(); return; }
  const b=$("#start"); b.disabled=true; $(".err").textContent="";
  const H={"X-Requested-By":"workstation-helper"};
  try {
    // a token fetched now, at the tap, good for one request: none lies in the open page
    const t = await fetch("/winhelp/token", {cache:"no-store", headers:H});
    if (!t.ok) throw new Error(await t.text());
    const {token} = await t.json();
    const r = await fetch("/winhelp/start", {method:"POST", cache:"no-store",
      headers:{...H, "Content-Type":"application/x-www-form-urlencoded"}, body:"token="+encodeURIComponent(token)});
    if (!r.ok) throw new Error(await r.text());
    const j = await r.json();
    heard = Date.now();
    if (j.line) addLine(j.at, j.line); // who asked, in the list at once: the helper's own words, as the record keeps them
    starting();
  } catch (e) { b.disabled=false; $(".err").textContent = String(e.message || e); }
});
// Every 2 s. The helper's own answer says what stands: "starting", "handing over" (the only word that starts the dashboard's wait), or a
// change that reloads this page with its record. An unmarked answer under 500 is the dashboard, back at this address.
async function poll(){
  let answered=false;
  try {
    const r = await fetch("/winhelp/state", {cache:"no-store", signal:AbortSignal.timeout(5000)});
    if (r.headers.get("X-Workstation-Helper")) {
      answered=true; heard = Date.now();
      const s = await r.json();
      if (s.handing_over) handover();
      else if (s.state === "starting") { if (!handedAt) starting(); }
      else if (s.mark !== body.dataset.mark || s.state !== body.dataset.state) { location.reload(); return; }
    } else if (r.status < 500) { location.replace("/"); return; }
  } catch (e) { /* no answer */ }
  if (handedAt) waiting();
  else if (!answered && askedAt) lostContact();
  setTimeout(poll, 2000);
}
setTimeout(poll, 2000);
setInterval(()=>{ if (handedAt) waiting(); }, 1000);
"##;

/// The page's footer: only what holds (review A6). Who can ask, what a request can do, and that each is kept in the record.
pub const FOOTER: &str = "Anyone on your private network (Tailscale) or on this PC can start Linux; nothing else. Each request is kept in the record.";

/// One list row: the time (UTC text until the browser's script shows local time) and the entry's line. On the page itself the helper's
/// start reads "Watching for Linux since HH:MM"; the record page keeps the record's own text.
fn rows(entries: &[Entry], page: bool) -> String {
    entries
        .iter()
        .map(|e| {
            let utc = utc_text(e.at);
            if page && e.kind == crate::record::Kind::HelperStarted {
                format!(r#"<li><time class="mono" data-t="{at}">{utc}</time><span>Watching for Linux since <span data-t="{at}" data-when="date">{utc}</span></span></li>"#, at = e.at)
            } else {
                format!(r#"<li><time class="mono" data-t="{}">{}</time><span>{}</span></li>"#, e.at, utc, esc(&e.text()))
            }
        })
        .collect()
}

pub fn render(v: &View) -> String {
    let rows = rows(v.entries, true);
    // "at" only when the helper saw Linux go down; Linux already down at its start gives no stop time, only a time it was before
    let when = match v.since {
        Some(s) if v.since_before => format!(
            r#"<div class="when unk"><p class="mono">Linux stopped: time unknown, before <span data-t="{s}" data-when="today">{utc}</span> (when this helper started)</p><div id="downfor"><small class="mono" id="agol">down for at least</small><b class="mono" id="ago"></b></div></div>"#,
            utc = utc_text(s)
        ),
        Some(s) => format!(
            r#"<div class="when"><div><small class="mono">Linux stopped at</small><b class="mono"><time data-t="{s}">{utc}</time></b></div><div id="downfor" style="text-align:right"><small class="mono" id="agol">down for</small><b class="mono" id="ago"></b></div></div>"#,
            utc = utc_text(s)
        ),
        None => String::new(), // fallback: before the first stop is seen there is no time to show
    };
    let mark = v.entries.last().map(|e| format!("{}-{}", e.at, e.kind.name())).unwrap_or_default(); // fallback: an empty record has no mark
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Linux is stopped · Workstation</title><style>{STYLE}</style></head>
<body data-since="{since}" data-before="{before}" data-state="{state}" data-mark="{mark}"><main>
<div class="top">Workstation · Windows helper</div>
<h1>Linux is stopped</h1>
<p class="sub">Start it below; the dashboard comes back on this page by itself, in about half a minute.</p>
<p class="heard" id="heard" role="status" hidden></p>
<p class="heard" id="clock" hidden></p>
<section class="card">{when}<h2 class="what">What happened</h2><ul class="rec">{rows}</ul>
<div class="act"><button id="start" type="button">Start Linux now</button><p class="note" id="note" hidden></p></div>
<p class="err" role="alert"></p></section>
<footer><p>{footer}</p><a class="reclink" href="/winhelp/record">Open the record</a><p class="ver">Helper {ver} · port {port}</p></footer>
</main><script>{TIMES_JS}{SCRIPT}</script></body></html>
"#,
        since = v.since.map(|s| s.to_string()).unwrap_or_default(), // fallback: no stop time seen yet leaves the attribute empty
        before = u8::from(v.since_before),
        state = state_name(v),
        mark = esc(&mark),
        ver = esc(crate::VERSION),
        port = v.port,
        footer = esc(FOOTER),
    )
}

/// The kept record as a page for a phone (the last entries; older ones are dropped, `record::KEEP`), newest last, in local time.
pub fn record_page(entries: &[Entry]) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Record · Workstation</title><style>{STYLE}</style></head>
<body><main>
<a href="/winhelp/" class="back">← Back</a>
<h1>Record</h1>
<p class="sub">Windows helper {ver}. Newest entry last; older ones are dropped. Times are your local time.</p>
<section class="card"><ul class="rec">{rows}</ul></section>
</main><script>{TIMES_JS}</script></body></html>
"#,
        ver = esc(crate::VERSION),
        rows = rows(entries, false),
    )
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Kind;

    #[test]
    fn page_escapes_and_says_only_what_holds() {
        let es = [Entry { at: 5, kind: Kind::StartedElsewhere, detail: "<b>x</b>".into() }];
        let v = View { since: Some(5), since_before: false, starting: false, handing_over: false, port: 8765, entries: &es };
        let p = render(&v);
        assert!(p.contains("&lt;b&gt;x&lt;/b&gt;"));
        assert!(!p.contains("<b>x</b>"));
        assert!(p.contains("Start Linux now"));
        assert!(!p.contains("VPN"), "the VPN card is not in this version");
        // review A6: the two untrue sentences are gone, and the kept record is one link away
        assert!(!p.contains("this PC only") && !p.contains("is a tap"), "{p}");
        assert!(p.contains("Anyone on your private network (Tailscale) or on this PC can start Linux; nothing else") && p.contains(r#"href="/winhelp/record""#), "{p}");
        assert_eq!(state_json(&v), r#"{"state":"stopped","handing_over":false,"since":5,"mark":"5-started-elsewhere","version":"0.1.4"}"#.replace("0.1.4", crate::VERSION));
    }

    fn view(since_before: bool, entries: &[Entry]) -> String {
        render(&View { since: Some(1000), since_before, starting: false, handing_over: false, port: 8765, entries })
    }

    /// Page fix 1: "stopped at" only when the helper saw Linux go down; else "stopped before" its own start. Under a minute is "under 1 min".
    #[test]
    fn the_stop_time_says_what_is_known() {
        let at = view(false, &[]);
        assert!(at.contains("Linux stopped at"), "{at}");
        assert!(!at.contains("time unknown") && !at.contains("when this helper started"), "{at}");
        let before = view(true, &[]);
        assert!(before.contains("(when this helper started)") && !before.contains("Linux stopped before"), "{before}");
        assert!(at.contains("down for under 1 min") || (at.contains("under 1 min") && at.contains("down for")), "{at}");
        assert!(!at.contains("over 0 min"), "{at}");
    }

    /// Page fix 2: the script puts the line a Start answer carries into the list at once.
    #[test]
    fn the_script_shows_the_start_line_at_once() {
        let p = view(false, &[]);
        assert!(p.contains("j.line") && p.contains("j.at"), "the script reads the line and its time from the Start answer: {p}");
    }

    /// Page fix 3: the no-return limit is 2 min.
    #[test]
    fn no_return_is_a_state_of_its_own() {
        let p = view(false, &[]);
        assert!(p.contains("const NO_RETURN_S=120"), "{p}");
    }

    /// Round 3, 2: the hand-over is claimed only on the helper's word; polls that fail without it say contact is lost, nothing more.
    #[test]
    fn no_hand_over_claim_without_the_field() {
        let p = view(false, &[]);
        assert!(p.contains("if (s.handing_over) handover();"), "{p}");
        assert!(!p.contains("handover();") || p.matches("handover();").count() == 2, "handover() only on the field and on a page served in that state: {p}");
        assert!(!p.contains("else if (!answered && askedAt) handover") && !p.contains("!handedAt) handover();"), "a missed poll is no hand-over: {p}");
        assert!(p.contains(r#""Lost contact with the helper at ""#) && p.contains(r#""; Linux may still be starting""#), "{p}");
        assert!(p.contains(r#""Linux is running; waiting for its dashboard""#), "{p}");
    }

    /// Round 3, 3 and 4: the wait has a visible limit, and what went quiet is named.
    #[test]
    fn the_wait_is_counted_and_the_quiet_one_is_named() {
        let p = view(false, &[]);
        assert!(p.contains(r#""waiting " + m"#) && p.contains(r#"" of 2:00""#), "{p}");
        assert!(p.contains(r#"(secs < HALF_MINUTE_S ? ", in about half a minute." : ".")"#), "{p}");
        assert!(p.contains(r#""The dashboard hasn't answered since ""#) && p.contains(r#""No answer from the helper since ""#), "{p}");
        assert!(!p.contains("the helper or the dashboard"), "{p}");
    }

    /// Round 3, 5: the failure screen says the address belongs to the dashboard, lists the page's own events, has no record link.
    #[test]
    fn the_failure_screen_stands_on_its_own() {
        let p = view(false, &[]);
        assert!(p.contains("This address now belongs to the dashboard; the helper page and its record are offline while Linux runs."), "{p}");
        assert!(p.contains("check whether the dashboard window or service is running on the PC"), "{p}");
        assert!(p.contains(r#"<h2 class="what">What happened</h2>"#) && p.contains(".lost .what{display:block}"), "{p}");
        assert!(p.contains(".lost .when,.lost .reclink{display:none}"), "the record link is gone on the failure screen: {p}");
        assert!(p.contains("Try the dashboard again") && !p.contains("Reload"), "{p}");
    }

    /// Round 2, 1: the hand-over headline; one count from then.
    #[test]
    fn a_hand_over_is_said_as_such() {
        let p = view(false, &[]);
        assert!(p.contains("handedAt=Date.now()") && p.contains(r##"$("#downfor").hidden=true"##), "one count: the down-for box goes at the hand-over: {p}");
    }

    /// Round 2, 2: after 2 min of no dashboard: the count in the headline, Chrome Remote Desktop, "Try the dashboard again".
    #[test]
    fn no_return_points_to_remote_desktop_not_reload() {
        let p = view(false, &[]);
        assert!(p.contains(r#""Linux is running but its dashboard hasn't answered for ""#) && p.contains("Math.floor(secs/60)"), "{p}");
        assert!(p.contains("open Chrome Remote Desktop"), "{p}");
        assert!(p.contains("that's expected while the dashboard is down"), "{p}");
    }

    /// Round 2, 3: the unknown stop time is a sentence, not a label over a time that reads as the stop.
    #[test]
    fn an_unknown_stop_time_is_a_sentence() {
        let p = view(true, &[]);
        assert!(p.contains(r#"Linux stopped: time unknown, before <span data-t="1000" data-when="today">"#), "{p}");
        assert!(p.contains("(when this helper started)") && !p.contains("Linux stopped before") && !p.contains("Linux stopped at"), "{p}");
        assert!(p.contains(r#"e.dataset.when"#) && p.contains(r#"" today""#) && p.contains(r#"" on ""#), "the script adds today, or the date: {p}");
    }

    /// Round 2, 4: the version only in the footer; the helper's start reads "Watching for Linux since HH:MM"; the record page says "Helper started".
    #[test]
    fn the_version_is_not_in_the_event_line() {
        let es = [Entry { at: 5, kind: Kind::HelperStarted, detail: crate::VERSION.into() }];
        let p = render(&View { since: Some(5), since_before: true, starting: false, handing_over: false, port: 8765, entries: &es });
        assert!(p.contains("Watching for Linux since ") && !p.contains(&format!("Helper {} started", crate::VERSION)), "{p}");
        assert_eq!(p.matches(&format!("Helper {}", crate::VERSION)).count(), 1, "the footer only: {p}");
        let r = record_page(&es);
        assert!(r.contains("<span>Helper started</span>") && r.contains(&format!("Windows helper {}", crate::VERSION)), "{r}");
    }

    /// Page fix 4: the record page is HTML for a phone: viewport, wrapped text, light and dark colours, a Back link first, local times.
    #[test]
    fn the_record_page_reads_on_a_phone() {
        let es = [
            Entry { at: 951_782_400, kind: Kind::HelperStarted, detail: "0.1.4".into() },
            Entry { at: 951_782_460, kind: Kind::Problem, detail: "x".repeat(300) },
        ];
        let p = record_page(&es);
        assert!(p.contains(r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#), "{p}");
        assert!(p.contains("prefers-color-scheme:dark") && p.contains("overflow-wrap:anywhere"), "{p}");
        let back = p.find(r#"href="/winhelp/""#).expect("a Back link");
        assert!(p[back..].starts_with(r#"href="/winhelp/" class="back">"#) && back < p.find("<li").unwrap(), "{p}");
        assert!(p.contains(r#"data-t="951782400""#), "times are formatted in the browser");
        assert!(p.contains("2000-02-29 00:00 UTC"), "the no-script text is UTC date and time, not seconds: {p}");
        assert!(!p.contains(">951782400<"), "no epoch seconds on show: {p}");
        // the colours match the main page
        assert!(p.contains("--bg:#f1f2f6") && p.contains("--bg:#12141a"), "{p}");
    }

    /// Page fix 4: the footer's record link is a block at least 44 px high and wide, not inline in the sentence.
    #[test]
    fn the_record_link_is_a_tap_target() {
        let p = view(false, &[]);
        assert!(p.contains(r#"<a class="reclink" href="/winhelp/record">"#), "{p}");
        assert!(p.contains(".reclink{display:flex") && p.contains("min-height:44px") && p.contains("min-width:44px"), "{p}");
    }

    /// Page fix 5: no switch-like pill, no caption that repeats the heading, the version line last.
    #[test]
    fn small_fixes() {
        let p = view(false, &[]);
        assert!(!p.contains(r#"class="dot""#) && !p.contains(".dot{"), "{p}");
        assert!(!p.contains("Starts Linux and its dashboard; about half a minute."), "{p}");
        assert!(p.contains("Anyone on your private network (Tailscale) or on this PC can start Linux; nothing else"), "{p}");
        let (rec, ver) = (p.find("/winhelp/record").unwrap(), p.find("Helper 0.1.4 · port 8765").expect("the version line"));
        assert!(rec < ver, "the version line is last: {p}");
    }

    /// Stop time unknown: "down for at least N min" from the helper's start, hidden under a minute; known: "down for" / "under 1 min".
    #[test]
    fn the_duration_is_at_least_when_the_stop_is_unknown() {
        let p = view(true, &[]);
        assert!(p.contains(r#"data-before="1""#) && p.contains(r#""down for at least""#) && p.contains(r##"$("#downfor").hidden = before && m < 1"##), "{p}");
        let k = view(false, &[]);
        assert!(k.contains(r#"data-before="0""#) && k.contains("under 1 min"), "{k}");
    }

    #[test]
    fn json_escapes() {
        assert_eq!(json_str("a\"b\\c\n<"), r#""a\"b\\c\u000a\u003c""#);
    }
}
