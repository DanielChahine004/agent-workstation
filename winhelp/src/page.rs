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

/// The state the page polls, and the mark it reloads on (a new record entry or a change of state).
pub fn state_json(v: &View) -> String {
    let mark = v.entries.last().map(|e| format!("{}-{}", e.at, e.kind.name()));
    format!(
        r#"{{"state":{},"since":{},"mark":{},"version":{}}}"#,
        json_str(if v.starting { "starting" } else { "stopped" }),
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
.handed .reclink{display:none}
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
// a time out of range or not a number is "time unknown", never "Invalid Date"
const hm=(t)=>{ const d=new Date(t*1000); return isNaN(d) ? "time unknown" : d.toLocaleTimeString([], {hour:"2-digit", minute:"2-digit", hourCycle:"h23"}); };
// HH:MM; with the date under it when it is not today. data-when: "today" adds " today" for today; "date" adds nothing; both add " on D Mon" for another day.
function stamp(e){ const t=+e.dataset.t, d=new Date(t*1000), other=d.toDateString() !== new Date().toDateString();
  if (isNaN(d)) { e.textContent="time unknown"; return; }
  const dm=d.toLocaleDateString([], {day:"numeric", month:"short"});
  e.textContent=hm(t);
  if (e.dataset.when) { if (other) e.textContent += " on " + dm; else if (e.dataset.when === "today") e.textContent += " today"; return; }
  if (other) { const s=document.createElement("span"); s.className="day"; s.textContent=dm; e.appendChild(s); } }
document.querySelectorAll("[data-t]").forEach(stamp);
"##;

const SCRIPT: &str = r##"
const NO_RETURN_S=120, HALF_MINUTE_S=30;
// sentAt: when the wait for the dashboard began, on performance.now() (a wall-clock jump moves no wait). It begins at the helper's OK Start
// answer (the helper frees the address right after it), or when a Start's answer was lost (maybe: the Start may have been sent). Nothing
// says whether Linux runs. startedAt: the wall time shown. heard: the last answer from the helper.
let sentAt=0, startedAt=0, maybe=false, failed=false, checking=false, heard=Date.now(), timer=0;
function ago(){ if(sentAt) return; const s=+body.dataset.since; if(!s) return; const m=Math.floor(Math.max(0, Date.now()/1000-s)/60);
  const before = body.dataset.before === "1";
  // stop not seen by the helper: the time down is only known from the helper's start, so "at least", and nothing while under a minute
  $("#downfor").hidden = before && m < 1;
  $("#agol").textContent = before ? "down for at least" : "down for";
  $("#ago").textContent = m < 1 ? "under 1 min" : m < 60 ? m + " min" : Math.floor(m/60) + " h " + (m%60) + " min"; }
ago(); setInterval(ago, 15000);
function line(id, text){ const h=$(id); h.hidden=!text; h.textContent=text||""; }
function addLine(at, text){ const li=document.createElement("li"), t=document.createElement("time"), s=document.createElement("span");
  t.className="mono"; t.dataset.t=at; t.textContent=at; s.textContent=text; li.append(t, s); $(".rec").append(li); stamp(t); }
// fetch with a time limit: a call with no answer ends with an AbortError, not a wait with no end
function tfetch(url, opts, ms){ const c=new AbortController(), t=setTimeout(()=>c.abort(), ms);
  return fetch(url, {...opts, signal:c.signal}).finally(()=>clearTimeout(t)); }
const noAnswer=(e)=>e && (e.name === "AbortError" || e instanceof TypeError);
// The wait for the dashboard begins. This address is the dashboard's from here: the page's own address becomes "/", so a reload or a tap
// on the button lands on the dashboard, not on a path it does not serve.
function sent(at, may){ if(sentAt) return; sentAt=performance.now(); maybe=!!may; startedAt = at ? at*1000 : Date.now();
  body.classList.add("handed"); $("#downfor").hidden=true; history.replaceState(null, "", "/");
  addLine(Date.now()/1000, maybe ? "The answer to Start was lost; it may have been sent" : "The helper let go of this address; waiting for the dashboard"); }
// Has the dashboard (or the helper's page) answered at "/"? If so the page leaves for it.
async function probe(){
  try {
    const r = await tfetch("/", {cache:"no-store"}, 5000);
    if (r.headers.get("X-Workstation-Helper")) { location.reload(); return true; }
    if (r.status < 500) { location.replace("/"); return true; }
  } catch (e) { /* no answer */ }
  return false; }
function waiting(){
  const secs=(performance.now()-sentAt)/1000, b=$("#start"), note=$("#note");
  line("#heard", "The dashboard hasn't answered since " + hm(startedAt/1000));
  if (secs >= NO_RETURN_S && !failed) {
    // before the failure screen, ask the dashboard once more: a phone that slept may have missed its return
    if (!checking) { checking=true; probe().then((gone)=>{ checking=false; if(!gone) failed=true; waiting(); }); }
  }
  if (!failed) {
    const w=Math.min(secs, NO_RETURN_S), m=Math.floor(w/60), s=Math.floor(w%60);
    $("h1").textContent = maybe
      ? "Start may have been sent at " + hm(startedAt/1000) + "; Linux may be starting and this page will become the dashboard"
      : "Start sent at " + hm(startedAt/1000) + "; Linux is starting and this page will become the dashboard";
    $(".sub").textContent="This page opens the dashboard by itself when it answers" + (secs < HALF_MINUTE_S ? ", in about half a minute." : ".");
    line("#clock", "waiting " + m + ":" + String(s).padStart(2, "0") + " of 2:00 for the dashboard");
    b.disabled=true; b.textContent="Waiting for the dashboard…"; note.hidden=true;
  } else {
    body.classList.add("lost"); line("#clock", "");
    $("h1").textContent = (maybe ? "Linux may have been started at " : "Linux was started at ") + hm(startedAt/1000) + " but its dashboard hasn't answered for " + Math.floor(secs/60) + " min";
    $(".sub").textContent="This address now belongs to the dashboard; the helper page and its record are offline while Linux runs. To check the PC from your phone, open Chrome Remote Desktop and check whether the dashboard window or service is running on the PC.";
    b.disabled=false; b.textContent="Try the dashboard again";
    note.hidden=false; note.textContent="If it fails, your browser shows an error; that's expected while the dashboard is down.";
  } }
if (body.dataset.state === "starting") { sent(0, false); waiting(); }
// what the helper said, as text: its "error" field when the answer is JSON, else its text without the prefix; never raw JSON
async function said(r){ const txt = await r.text().catch(()=>""); let j=null; try { j=JSON.parse(txt); } catch (e) { /* plain text */ }
  return (j && typeof j.error === "string") ? j.error : txt.replace(/^workstation-helper:\s*/, "") || "The helper refused"; }
$("#start").addEventListener("click", async ()=>{
  if (sentAt) { location.href="/"; return; }
  const b=$("#start"); b.disabled=true; $(".err").textContent="";
  const H={"X-Requested-By":"workstation-helper"};
  let token;
  try {
    // a token fetched now, at the tap, good for one request: none lies in the open page
    const t = await tfetch("/winhelp/token", {cache:"no-store", headers:H}, 10000);
    if (!t.ok) throw new Error(await said(t));
    token = (await t.json()).token;
  } catch (e) { b.disabled=false; $(".err").textContent = noAnswer(e) ? "No answer from the helper" : String(e.message || e); return; }
  let r;
  try {
    r = await tfetch("/winhelp/start", {method:"POST", cache:"no-store",
      headers:{...H, "Content-Type":"application/x-www-form-urlencoded"}, body:"token="+encodeURIComponent(token)}, 10000);
  } catch (e) { sent(0, true); waiting(); return; } // no answer to the Start: it may have been sent
  if (!r.headers.get("X-Workstation-Helper")) { sent(0, true); waiting(); return; } // not the helper's answer (a proxy's empty 502): the same
  const txt = await r.text().catch(()=>""); let j=null; try { j=JSON.parse(txt); } catch (e) { /* not JSON */ }
  if (r.ok && j && j.ok===true) { heard=Date.now(); if (j.line) addLine(j.at, j.line); sent(j.at, false); waiting(); return; }
  if (r.ok && !j) { sent(0, true); waiting(); return; } // a 200 that is not the helper's JSON: the same
  b.disabled=false; $(".err").textContent = (j && typeof j.error === "string") ? j.error : txt.replace(/^workstation-helper:\s*/, "") || "The Start failed";
});
// Every 2 s, and at once when the page wakes. Before a Start: the helper's answer is its state (a change reloads this page, with its record);
// an unmarked answer under 500 is the dashboard, back at this address. After a Start: ask "/".
async function poll(){
  if (sentAt) { if (await probe()) return; waiting(); }
  else {
    let answered=false;
    try {
      const r = await tfetch("/winhelp/state", {cache:"no-store"}, 5000);
      if (r.headers.get("X-Workstation-Helper")) {
        answered=true; heard = Date.now();
        const s = await r.json();
        if (s.mark !== body.dataset.mark || s.state !== body.dataset.state) { location.reload(); return; }
      } else if (r.status < 500) { location.replace("/"); return; }
    } catch (e) { /* no answer */ }
    line("#heard", answered ? "" : "No answer from the helper since " + hm(heard/1000));
  }
  schedule(2000);
}
function schedule(ms){ clearTimeout(timer); timer=setTimeout(poll, ms); }
schedule(2000);
document.addEventListener("visibilitychange", ()=>{ if (!document.hidden) schedule(0); });
setInterval(()=>{ if (sentAt) waiting(); }, 1000);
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
        state = if v.starting { "starting" } else { "stopped" },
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
<a href="/" class="back">← Back</a>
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
        let v = View { since: Some(5), since_before: false, starting: false, port: 8765, entries: &es };
        let p = render(&v);
        assert!(p.contains("&lt;b&gt;x&lt;/b&gt;"));
        assert!(!p.contains("<b>x</b>"));
        assert!(p.contains("Start Linux now"));
        assert!(!p.contains("VPN"), "the VPN card is not in this version");
        // review A6: the two untrue sentences are gone, and the kept record is one link away
        assert!(!p.contains("this PC only") && !p.contains("is a tap"), "{p}");
        assert!(p.contains("Anyone on your private network (Tailscale) or on this PC can start Linux; nothing else") && p.contains(r#"href="/winhelp/record""#), "{p}");
        assert_eq!(state_json(&v), r#"{"state":"stopped","since":5,"mark":"5-started-elsewhere","version":"0.1.4"}"#.replace("0.1.4", crate::VERSION));
    }

    fn view(since_before: bool, entries: &[Entry]) -> String {
        render(&View { since: Some(1000), since_before, starting: false, port: 8765, entries })
    }

    /// Page fix 1: "stopped at" only when the helper saw Linux go down; else "stopped before" its own start. Under a minute is "under 1 min".
    #[test]
    fn the_stop_time_says_what_is_known() {
        let at = view(false, &[]);
        assert!(at.contains("Linux stopped at"), "{at}");
        assert!(!at.contains("Linux stopped: time unknown") && !at.contains("when this helper started"), "{at}");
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

    /// Round 3, 2: the page claims what the helper knows: an OK Start answer means the helper leaves; it never says Linux runs. A failed
    /// poll with no Start sent says only that nothing answered.
    #[test]
    fn the_page_claims_only_what_the_helper_knows() {
        let p = view(false, &[]);
        assert!(!p.contains("Linux is running") && !p.contains("Linux is up"), "{p}");
        assert!(p.contains(r#""Start sent at " + hm(startedAt/1000) + "; Linux is starting and this page will become the dashboard""#), "{p}");
        assert!(p.contains("sent(j.at, false); waiting();") && p.contains("if (sentAt) { if (await probe()) return; waiting(); }"), "{p}");
        assert!(p.contains(r#""No answer from the helper since ""#), "{p}");
        assert!(!p.contains("Lost contact") && !p.contains("handing"), "{p}");
    }

    /// Round 3, 3 and 4: the wait has a visible limit, and what went quiet is named.
    #[test]
    fn the_wait_is_counted_and_the_quiet_one_is_named() {
        let p = view(false, &[]);
        assert!(p.contains(r#""waiting " + m"#) && p.contains(r#"" of 2:00 for the dashboard""#), "{p}");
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
        assert!(p.contains(r#"(maybe ? "Linux may have been started at " : "Linux was started at ") + hm(startedAt/1000) + " but its dashboard hasn't answered for ""#) && p.contains("Math.floor(secs/60)"), "{p}");
        assert!(p.contains("open Chrome Remote Desktop") && p.contains("that's expected while the dashboard is down"), "{p}");
    }

    /// Round 2, 1: one count from the Start answer: the down-for box goes then.
    #[test]
    fn the_down_for_box_goes_at_the_start_answer() {
        let p = view(false, &[]);
        assert!(p.contains("sentAt=performance.now()") && p.contains(r##"$("#downfor").hidden=true"##), "{p}");
    }

    /// Review 1: after a Start the page's own address is "/", so a reload and the button land on the dashboard, and the dashboard poll asks "/".
    #[test]
    fn after_a_start_the_address_is_the_dashboards() {
        let p = view(false, &[]);
        assert!(p.contains(r#"history.replaceState(null, "", "/")"#), "{p}");
        assert!(p.contains(r#"if (sentAt) { location.href="/"; return; }"#), "the button goes to /: {p}");
        assert!(p.contains(r#"tfetch("/", {cache:"no-store"}, 5000)"#), "the dashboard poll asks /: {p}");
    }

    /// Review 2: a Start whose answer is lost (no answer, a proxy's empty 502, a non-JSON 200) starts the same wait, "may have been sent".
    #[test]
    fn a_lost_start_answer_starts_the_wait() {
        let p = view(false, &[]);
        assert!(p.contains(r#"catch (e) { sent(0, true); waiting(); return; }"#), "{p}");
        assert!(p.contains(r#"if (!r.headers.get("X-Workstation-Helper")) { sent(0, true); waiting(); return; }"#), "{p}");
        assert!(p.contains("if (r.ok && !j) { sent(0, true); waiting(); return; }"), "{p}");
        assert!(p.contains(r#""Start may have been sent at ""#) && p.contains(r#""Linux may have been started at ""#), "{p}");
        assert!(p.contains(r#"b.disabled=true; b.textContent="Waiting for the dashboard…""#), "the button stays disabled in the wait: {p}");
    }

    /// Review 3: the token and Start calls have a 10 s limit; a token that times out says "No answer from the helper" and frees the button.
    #[test]
    fn the_calls_have_a_time_limit() {
        let p = view(false, &[]);
        assert!(p.contains("new AbortController()") && p.contains("c.abort()"), "{p}");
        assert!(p.contains(r#"tfetch("/winhelp/token", {cache:"no-store", headers:H}, 10000)"#), "{p}");
        assert!(p.contains(r#"body:"token="+encodeURIComponent(token)}, 10000)"#), "{p}");
        assert!(p.contains(r#"b.disabled=false; $(".err").textContent = noAnswer(e) ? "No answer from the helper""#), "{p}");
    }

    /// Review 4: a failed Start shows its error text, never raw JSON.
    #[test]
    fn a_failed_start_shows_only_the_error_text() {
        let p = view(false, &[]);
        assert!(p.contains("j.ok===true") && p.contains("typeof j.error === \"string\""), "{p}");
        assert!(!p.contains("throw new Error(await r.text())"), "raw answer text must not become the message: {p}");
    }

    /// Review 5, 6, 7, 8: no record link during the wait; the wait runs on performance.now(); the dashboard is asked before the failure
    /// screen and when the page wakes; a bad time reads "time unknown".
    #[test]
    fn the_wait_is_robust() {
        let p = view(false, &[]);
        assert!(p.contains(".handed .reclink{display:none}"), "{p}");
        assert!(p.contains("(performance.now()-sentAt)/1000") && !p.contains("(Date.now()-sentAt)"), "{p}");
        assert!(p.contains("if (secs >= NO_RETURN_S && !failed)") && p.contains("probe().then((gone)=>"), "{p}");
        assert!(p.contains(r#"document.addEventListener("visibilitychange""#), "{p}");
        assert!(p.contains(r#"isNaN(d) ? "time unknown""#) && p.contains(r#"e.textContent="time unknown""#), "{p}");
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
        let p = render(&View { since: Some(5), since_before: true, starting: false, port: 8765, entries: &es });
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
        let back = p.find(r#"href="/""#).expect("a Back link to /, which is the dashboard once Linux is up");
        assert!(!p.contains(r#"href="/winhelp/""#), "no link to a page that is gone once Linux is up: {p}");
        assert!(p[back..].starts_with(r#"href="/" class="back">"#) && back < p.find("<li").unwrap(), "{p}");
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
