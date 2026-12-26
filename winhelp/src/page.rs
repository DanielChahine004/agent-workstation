//! The one page (plan/figs/winhelp_mock_390.png without its VPN card and its planned-stop bar) and its state answer.
//! Times go out as Unix seconds; the browser shows them in local time.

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

const STYLE: &str = r#"
:root{--bg:#f1f2f6;--card:#fff;--ink:#14161c;--soft:#555b66;--line:#e3e5ea;--brown:#7a4a00;--btn:#e9ecf1}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.4 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
main{max-width:420px;margin:0 auto;padding:14px 16px 24px}
.top{display:flex;justify-content:space-between;align-items:center;font-size:13px;font-weight:600;color:var(--soft)}
.dot{width:30px;height:18px;border-radius:9px;border:1px solid var(--line);background:#fff;display:flex;align-items:center;justify-content:center}
.dot i{width:8px;height:8px;border-radius:4px;background:var(--brown);display:block}
.starting .dot i{background:#2a6fd0}
h1{font-size:27px;margin:14px 0 4px;letter-spacing:-.01em}
.sub{margin:0 0 14px;color:var(--soft)}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:16px}
.mono{font-family:ui-monospace,"Cascadia Mono",Consolas,monospace}
.when{display:flex;justify-content:space-between;align-items:flex-end;padding-bottom:12px;border-bottom:1px solid var(--line)}
.when small{display:block;font-size:13px;color:var(--soft)}
.when b{font-size:17px}
.rec{list-style:none;margin:0;padding:0}
.rec li{display:flex;gap:14px;padding:10px 0;border-bottom:1px solid var(--line);font-size:15px}
.rec time{flex:0 0 72px;font-size:13px;color:var(--soft);padding-top:2px}
.act{display:flex;justify-content:space-between;align-items:center;gap:12px;padding-top:14px}
.act p{margin:0;font-size:14px;color:var(--soft)}
button{flex:0 0 auto;font:600 16px system-ui,-apple-system,"Segoe UI",sans-serif;padding:14px 16px;border-radius:10px;border:1px solid var(--line);background:var(--btn);color:var(--ink)}
button:disabled{opacity:.6}
.err{color:#a3261d;font-size:14px;margin:10px 0 0}
footer{margin-top:14px;font-size:12.5px;color:var(--soft)}
"#;

const SCRIPT: &str = r##"
const $=(s)=>document.querySelector(s), body=document.body;
const hm=(t)=>new Date(t*1000).toLocaleTimeString([], {hour:"2-digit", minute:"2-digit", hourCycle:"h23"});
document.querySelectorAll("time[data-t]").forEach((e)=>{ e.textContent = hm(+e.dataset.t); });
function ago(){ const s=+body.dataset.since; if(!s) return; const m=Math.max(0, Math.round((Date.now()/1000-s)/60));
  $("#ago").textContent = m < 60 ? m + " min" : Math.floor(m/60) + " h " + (m%60) + " min"; }
ago(); setInterval(ago, 15000);
function starting(){ body.classList.add("starting"); $("h1").textContent="Linux is starting";
  $(".sub").textContent="The dashboard comes back on this page by itself, in about half a minute.";
  const b=$("#start"); b.disabled=true; b.textContent="Starting…"; }
if (body.dataset.state === "starting") starting();
$("#start").addEventListener("click", async ()=>{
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
    starting();
  } catch (e) { b.disabled=false; $(".err").textContent = String(e.message || e); }
});
// Every 2 s: an answer marked by the helper is its state (a change reloads this page, with its record); no answer is the gap while
// Linux starts; an unmarked answer under 500 is the dashboard, back at this address.
async function poll(){
  try {
    const r = await fetch("/winhelp/state", {cache:"no-store"});
    if (r.headers.get("X-Workstation-Helper")) {
      const s = await r.json();
      if (s.mark !== body.dataset.mark || s.state !== body.dataset.state) { location.reload(); return; }
    } else if (r.status < 500) { location.replace("/"); return; }
  } catch (e) { /* no answer: Linux is starting and nothing holds the port yet */ }
  setTimeout(poll, 2000);
}
setTimeout(poll, 2000);
"##;

/// The page's footer: only what holds (review A6). Who can ask: anyone on this PC or the private network; what a request can do: start
/// Linux, nothing else; what is listed: every request and what the helper did by itself, the kept record one link away.
pub const FOOTER: &str = "Reachable from this PC and your private network (Tailscale). A request can only start Linux, and any program on this PC can make one; each is kept in the record";

pub fn render(v: &View) -> String {
    let rows: String = v
        .entries
        .iter()
        .map(|e| format!(r#"<li><time class="mono" data-t="{}">{}</time><span>{}</span></li>"#, e.at, e.at, esc(&e.text())))
        .collect();
    let (stopped, down_for) = if v.since_before { ("stopped before", "down for over") } else { ("stopped", "down for") };
    let when = match v.since {
        Some(s) => format!(r#"<div class="when"><div><small class="mono">{stopped}</small><b class="mono"><time data-t="{s}">{s}</time></b></div><div style="text-align:right"><small class="mono">{down_for}</small><b class="mono" id="ago"></b></div></div>"#),
        None => String::new(), // fallback: before the first stop is seen there is no time to show
    };
    let mark = v.entries.last().map(|e| format!("{}-{}", e.at, e.kind.name())).unwrap_or_default(); // fallback: an empty record has no mark
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Linux is stopped · Workstation</title><style>{STYLE}</style></head>
<body data-since="{since}" data-state="{state}" data-mark="{mark}"><main>
<div class="top"><span>Workstation · Windows helper</span><span class="dot"><i></i></span></div>
<h1>Linux is stopped</h1>
<p class="sub">The dashboard comes back on this page by itself once Linux runs.</p>
<section class="card">{when}<ul class="rec">{rows}</ul>
<div class="act"><p>Starts Linux and its dashboard; about half a minute.</p><button id="start" type="button">Start Linux now</button></div>
<p class="err" role="alert"></p></section>
<footer>Helper {ver} · port {port} · {footer} (<a href="/winhelp/record">record</a>).</footer>
</main><script>{SCRIPT}</script></body></html>
"#,
        since = v.since.map(|s| s.to_string()).unwrap_or_default(), // fallback: no stop time seen yet leaves the attribute empty
        state = if v.starting { "starting" } else { "stopped" },
        mark = esc(&mark),
        ver = esc(crate::VERSION),
        port = v.port,
        footer = esc(FOOTER),
    )
}

/// The kept record as text (the last entries; older ones are dropped, `record::KEEP`), newest last, times in UTC (the page shows local time; this is the plain list).
pub fn record_text(entries: &[Entry]) -> String {
    let mut o = format!(
        "Windows helper {} record: the last {} entries (older ones are dropped), times in seconds since 1970 (UTC)\n",
        crate::VERSION,
        entries.len()
    );
    for e in entries {
        o.push_str(&format!("{}\t{}\n", e.at, e.text()));
    }
    o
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
        assert!(p.contains("any program on this PC can make one") && p.contains(r#"href="/winhelp/record""#));
        assert_eq!(state_json(&v), r#"{"state":"stopped","since":5,"mark":"5-started-elsewhere","version":"0.1.4"}"#.replace("0.1.4", crate::VERSION));
    }

    #[test]
    fn json_escapes() {
        assert_eq!(json_str("a\"b\\c\n<"), r#""a\"b\\c\u000a\u003c""#);
    }
}
