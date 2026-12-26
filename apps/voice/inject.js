// Voice call add-on, loaded by the dashboard page after start (apps/voice/app.toml `inject`).
// It puts three things into the page, as the Python dashboard has them: the header's call button (with the answering-model button), the call
// bar with its transcript, and the voice connector card on the Map (approve, refuse, disconnect, "Voice may act", "Answer by voice", "Answer by tap").
// In: GET /apps/voice/api/state every 4 s (server.py: the `voice` block from voice.json and the `connector` block from the connector's files).
// Out: the call itself goes only between this page and the voice server (token + WebSocket); the card posts to the dashboard's /api/connector/*.
(function () {
  "use strict";
  var me = document.currentScript && document.currentScript.src && /\/apps\/([a-z0-9-]+)\/inject\.js/.exec(document.currentScript.src);
  if (!me) throw new Error("voice add-on: cannot tell its own folder name from the script address");
  var BASE = "/apps/" + me[1];
  var $ = function (id) { return document.getElementById(id); };
  var hdrEl = document.querySelector(".hdr"), right = hdrEl && hdrEl.querySelector(".topright"), live = $("live");
  if (!hdrEl || !right || !live || !hdrEl.querySelector(".tabs")) throw new Error("voice add-on: the dashboard header has no .hdr, .tabs, .topright and #live to put the call button beside");

  var style = document.createElement("style");
  style.id = "voice-addon-css";
  style.textContent = String.raw`/* Voice call (plan/specs/voice_call_in_app.md): the header's call button, the bar pinned above the page bottom, its transcript */
.callbtn { display: inline-flex; align-items: center; justify-content: center; width: 44px; height: 44px; min-height: 44px; padding: 0; border-radius: 999px; background: var(--panel); color: var(--muted); flex: none; }
.callbtn svg { width: 18px; height: 18px; }
.callbtn.on { color: #fff; background: var(--ok); border-color: var(--ok); }
.callbtn[hidden], .localsw[hidden] { display: none !important; }
/* a small round button like the bell: a name pill here made the phone's second header row heavy and uneven (the user, 10 Dec 2026).
   The chosen model's name is in the button's label for screen readers, in the list, and in the call bar during a call. */
.localsw { position: relative; display: inline-flex; align-items: center; justify-content: center; width: 32px; height: 44px; min-height: 44px; padding: 0; border: 0; background: none; box-shadow: none; color: var(--muted); flex: none; font-size: 0.9rem; }
.localsw span { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
.localsw i { display: inline-flex; align-items: center; justify-content: center; width: 32px; height: 32px; border-radius: 999px; background: var(--panel); border: 1px solid var(--line); font-style: normal; }
.localsw i::before { content: "\25BE"; } .localsw.local i::before { content: "\25C6"; }
.localsw.local { color: var(--accent); font-weight: 600; } .localsw.local i { border-color: var(--accent); }
.localsw:disabled { opacity: 0.6; }
.modelpop { position: fixed; left: 16px; right: 16px; top: 64px; z-index: 70; max-width: 420px; margin: 0 auto; display: grid; gap: 6px; padding: 10px; border-radius: 12px; background: var(--panel); border: 1px solid var(--line); box-shadow: 0 8px 28px rgba(0, 0, 0, 0.22); }
.modelpop[hidden] { display: none !important; }
.modelpop .mp-t { margin: 0; font-size: 0.8rem; color: var(--muted); }
.modelpop button { display: block; width: 100%; min-height: 44px; text-align: left; border-radius: 10px; background: var(--soft); white-space: normal; }
.modelpop button[aria-checked="true"] { border-color: var(--accent); color: var(--accent); font-weight: 600; }
.modelpop button:disabled { opacity: 0.7; }
.modelpop .mp-why { display: block; font-size: 0.78rem; font-weight: 400; color: var(--muted); }
.modelpop .mp-err { margin: 0; color: var(--bad); font-size: 0.85rem; }
.cb-who { margin: 0; font-size: 0.85rem; color: var(--muted); }
.cb-who[hidden] { display: none !important; }
.cb-who.local { color: var(--accent); font-weight: 600; }
.cb-who.local::before { content: "\25C6  "; }
body.oncall { --callh: 124px; padding-bottom: var(--callh); }
body.oncall .sh { bottom: var(--callh); height: calc(85dvh - var(--callh)); }
body.oncall .toast { bottom: calc(var(--callh) + 12px); }
body.oncall .pushpanel { bottom: var(--callh); }
.callbar { position: fixed; left: 0; right: 0; bottom: 0; z-index: 60; background: var(--panel); border-top: 1px solid var(--line); box-shadow: 0 -6px 24px rgba(0, 0, 0, 0.14);
  display: grid; gap: 8px; padding: 8px max(16px, env(safe-area-inset-right, 0px)) calc(8px + env(safe-area-inset-bottom, 0px)) max(16px, env(safe-area-inset-left, 0px)); }
.callbar[hidden], .calllog[hidden], .cb-msg[hidden] { display: none !important; }
.callbar > * { width: 100%; max-width: 720px; margin: 0 auto; box-sizing: border-box; }
.cb-row { display: flex; gap: 8px; }
.cb-row button { min-height: 44px; border-radius: 10px; white-space: nowrap; }
.cb-state { flex: 1 1 auto; min-width: 0; display: flex; align-items: center; gap: 8px; text-align: left; background: var(--soft); }
.cb-st { font-weight: 600; text-transform: capitalize; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.cb-dot { flex: none; width: 10px; height: 10px; border-radius: 50%; background: var(--faint); }
.callbar[data-s="ready"] .cb-dot { background: var(--ok); }
.callbar[data-s="listening"] .cb-dot { background: var(--bad); }
.callbar[data-s="thinking"] .cb-dot, .callbar[data-s="starting"] .cb-dot { background: var(--queue); }
.callbar[data-s="speaking"] .cb-dot { background: var(--accent); }
.cb-meter { flex: 1 1 24px; min-width: 24px; max-width: 64px; height: 4px; margin-left: auto; border-radius: 2px; background: var(--line); overflow: hidden; }
.cb-meter i { display: block; height: 100%; width: 0; background: var(--accent); }
.cb-open[aria-pressed="true"] { border-color: var(--accent); color: var(--accent); font-weight: 600; }
.cb-hang { color: #fff; background: var(--bad); border-color: var(--bad); font-weight: 600; }
.callbar[data-s="ended"] .cb-hang { color: var(--ink); background: var(--soft); border-color: var(--line); }
.callbar[data-s="ended"] .cb-st { text-transform: none; }
.cb-msg { margin: 0; font-size: 0.88rem; line-height: 1.35; color: var(--ink); }
.callbar[data-s="ended"] .cb-talk, .callbar[data-s="ended"] .cb-open, .callbar[data-s="ended"] .cb-meter { display: none; }
.cb-talk { min-height: 52px; border-radius: 12px; border: none; font-size: 1.05rem; font-weight: 600; color: #fff; background: var(--accent); touch-action: none; user-select: none; -webkit-user-select: none; }
.cb-talk.on { background: var(--bad); }
.cb-talk:disabled { opacity: 0.45; }
.calllog { position: fixed; left: 0; right: 0; bottom: var(--callh, 124px); z-index: 59; max-height: min(60dvh, 520px); display: flex; flex-direction: column;
  background: var(--bg); border: 1px solid var(--line); border-bottom: 0; border-radius: 16px 16px 0 0; box-shadow: 0 -8px 30px rgba(0, 0, 0, 0.18); max-width: 720px; margin: 0 auto; }
.cl-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 6px 8px 6px 16px; border-bottom: 1px solid var(--line); font-family: var(--f-display); font-weight: 600; }
.cl-x { width: 44px; height: 44px; padding: 0; display: inline-flex; align-items: center; justify-content: center; background: none; border: 0; color: var(--muted); }
.cl-x svg { width: 18px; height: 18px; }
.cl-list { overflow-y: auto; overscroll-behavior: contain; padding: 10px 16px 12px; display: flex; flex-direction: column; gap: 8px; }
.cl-none { margin: 0; color: var(--muted); font-size: 0.9rem; }
.clm { padding: 7px 11px; border-radius: 12px; border: 1px solid var(--line); max-width: 88%; overflow-wrap: anywhere; font-size: 0.92rem; line-height: 1.4; background: var(--panel); align-self: flex-start; }
.clm b { display: block; font-size: 0.72rem; color: var(--muted); font-weight: 600; }
.clm.you { align-self: flex-end; background: var(--accent-soft); }
.clm.pushed { background: color-mix(in srgb, var(--queue) 14%, var(--panel)); }
.clm.error { align-self: stretch; max-width: none; background: color-mix(in srgb, var(--bad) 12%, var(--panel)); }
/* a header whose tabs no longer fit beside the call button: the buttons take a second row, as for a stale status (no cut tab) */
.hdr.hdr-wrap { flex-wrap: wrap; row-gap: 0; }
.hdr.hdr-wrap .topright { margin-left: auto; }
.conn { display: grid; gap: 6px; padding: 10px 12px; margin-bottom: 8px; border-radius: 12px; border: 1px solid var(--line); background: var(--panel); }
.conn:empty { display: none; }
.conn.pend { border-color: var(--accent); background: var(--accent-soft); }
.conn .cx { font-size: 0.92rem; }
.conn .cx b { letter-spacing: 0.12em; }
.conn .cb { display: flex; gap: 8px; }
.conn .cb button { min-height: 40px; padding: 0 14px; }
.conn .cb input { width: 5.5em; min-height: 40px; padding: 0 10px; font-size: 1.1rem; letter-spacing: 0.15em; text-transform: uppercase; }
.conn .crow { align-items: center; justify-content: space-between; }
.conn .cwarn { font-weight: 600; }
.conn .crow .hint { display: block; font-size: 0.8rem; color: var(--muted); }
.conn .cb .swbtn { min-height: 0; padding: 0; }
.conn.off { display: none; }
button.danger { color: var(--bad); }
button.danger.solid { background: var(--bad); color: #fff; border-color: var(--bad); }
dialog.confirm { border: 1px solid var(--line); border-radius: 14px; background: var(--panel); color: var(--ink);
  padding: 18px; width: min(360px, calc(100vw - 32px)); box-shadow: 0 12px 40px rgba(0,0,0,.25); }
dialog.confirm::backdrop { background: rgba(10, 14, 20, 0.45); }
dialog.confirm h3 { font-size: 1.05rem; margin: 0 0 6px; }
dialog.confirm p { margin: 0 0 6px; color: var(--muted); font-size: 0.9rem; }
dialog.confirm .row2 { display: flex; gap: 10px; justify-content: flex-end; margin-top: 14px; }
dialog.confirm .row2 button { min-height: 44px; padding: 8px 16px; }
body.pcdown #callbtn, body.pcdown #localsw { display: none !important; }
`;
  document.head.append(style);

  var html = function (s) { var t = document.createElement("template"); t.innerHTML = s.trim(); return t.content.firstElementChild; };
  // header order, as Python's: call, model, bell, live. The bell (push add-on) takes its place before #live; these two go before the bell when it is there already.
  const slot = document.getElementById("pushapp-bell") || live;
  right.insertBefore(html('<button type="button" class="callbtn" id="callbtn" hidden aria-label="Start a voice call" title="Voice call"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M22 16.9v3a2 2 0 0 1-2.2 2 19.8 19.8 0 0 1-8.6-3.1 19.5 19.5 0 0 1-6-6A19.8 19.8 0 0 1 2.1 4.2 2 2 0 0 1 4.1 2h3a2 2 0 0 1 2 1.7c.1.9.4 1.8.7 2.7a2 2 0 0 1-.5 2.1L8 9.8a16 16 0 0 0 6 6l1.3-1.3a2 2 0 0 1 2.1-.4c.9.3 1.8.6 2.7.7a2 2 0 0 1 1.7 2z"/></svg></button>'), slot);
  right.insertBefore(html('<button type="button" class="localsw" id="localsw" aria-haspopup="true" aria-expanded="false" aria-controls="modelpop" aria-label="Answering model: Claude" title="Answering model: Claude" hidden><span id="localsw-t">Claude</span><i aria-hidden="true"></i></button>'), slot);
  document.body.append(html('<aside class="calllog" id="calllog" role="dialog" aria-modal="false" aria-labelledby="cl-title" hidden>' +
    '<div class="cl-head"><span id="cl-title">Call transcript</span><button type="button" class="cl-x" id="cl-x" aria-label="Close the transcript"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg></button></div>' +
    '<div class="cl-list" id="cl-list" aria-live="polite"><p class="cl-none" id="cl-none">Nothing said yet.</p></div></aside>'));
  document.body.append(html('<div class="modelpop" id="modelpop" role="group" aria-label="Answering model" hidden></div>'));
  document.body.append(html('<div class="callbar" id="callbar" role="region" aria-label="Voice call" hidden><div class="cb-row">' +
    '<button type="button" class="cb-state" id="cb-state" aria-expanded="false" aria-controls="calllog" title="Show the transcript"><i class="cb-dot"></i><span class="cb-st" id="cb-st">starting</span><span class="cb-meter"><i id="cb-lvl"></i></span></button>' +
    '<button type="button" class="cb-open" id="cb-open" aria-pressed="false">Open mic</button><button type="button" class="cb-hang" id="cb-hang">Hang up</button></div>' +
    '<p class="cb-who" id="cb-who" hidden></p><p class="cb-msg" id="cb-msg" hidden></p><button type="button" class="cb-talk" id="cb-talk" disabled>Hold to talk</button></div>'));
  document.body.append(html('<dialog class="confirm" id="vconfirm" aria-labelledby="vcf-title"><h3 id="vcf-title"></h3><p id="vcf-body"></p>' +
    '<div class="row2"><button type="button" id="vcf-no" autofocus>Cancel</button><button type="button" id="vcf-yes"></button></div></dialog>'));
  var planuse = $("planuse");
  var connEl = html('<section class="conn" id="conn" data-tab="map" hidden aria-label="Claude voice connector"></section>');
  if (planuse && planuse.parentNode) planuse.after(connEl); else throw new Error("voice add-on: the Map has no #planuse to put the connector card after");
  var sel = document.querySelector('.tab[aria-selected="true"]');
  connEl.hidden = !sel || sel.dataset.go !== "map";   // the page's tab switch sets this from now on, for every [data-tab] element

  // ---- the voice call (Python's "Voice call in the app": capture and playback from voice_audio.js, token and WebSocket to the voice server)
    const btn = $("callbtn"), bar = $("callbar"), stEl = $("cb-st"), stateB = $("cb-state"), openB = $("cb-open"), hang = $("cb-hang"),
        talk = $("cb-talk"), who = $("cb-who"), lsw = $("localsw"), pop = $("modelpop"), msg = $("cb-msg"), lvl = $("cb-lvl"), log = $("calllog"), list = $("cl-list"), none = $("cl-none");
  const KEY = "jobs-call-open";
  const C = { voice: null, phase: "idle", ws: null, audio: null, busy: false, pending: null, barged: 0, turn: 0, pushedTurn: null,
              claudeEl: null, mode: "ptt", why: "", model: null, local: false, pick: null };   // pick: null = Claude, else {id, name} of a local model   // phase: idle | starting | open | ended
  window.wsCallOpen = () => C.phase === "starting" || C.phase === "open";   // the page's new-build reload waits while true
  const remember = (on) => { try { if (on) sessionStorage.setItem(KEY, "1"); else sessionStorage.removeItem(KEY); } catch (e) {} };
  const fit = () => document.body.style.setProperty("--callh", bar.hidden ? "0px" : bar.offsetHeight + "px");
  if (window.ResizeObserver) new ResizeObserver(fit).observe(bar);
  const hdr = btn.closest(".hdr"), nav = hdr.querySelector(".tabs");
  const roomy = () => {   // the tabs must stay whole: when they no longer fit beside the buttons, the buttons take a second row
    hdr.classList.remove("hdr-wrap");
    if (!btn.hidden && nav.scrollWidth > nav.clientWidth + 1) hdr.classList.add("hdr-wrap");
  };
  window.addEventListener("resize", roomy);
  // the tabs also change by themselves (the Machine pill's text) and another add-on adds buttons (the bell): measure again every second as Python does
  setInterval(roomy, 1000);
  if (window.ResizeObserver) new ResizeObserver(roomy).observe(right);

  function setState(s) {
    bar.dataset.s = s; stEl.textContent = s;
    btn.classList.toggle("on", s !== "ended");
    lsw.disabled = s !== "ended" && C.phase !== "idle"; if (lsw.disabled) showPop(false);   // the model is fixed when the call opens
  }
  function showBar() { bar.hidden = false; document.body.classList.add("oncall"); fit(); }
  function closeBar() { bar.hidden = true; showLog(false); document.body.classList.remove("oncall"); btn.classList.remove("on"); fit(); C.phase = "idle"; btn.hidden = !C.voice; lsw.hidden = btn.hidden; lsw.disabled = false; roomy(); }
  function showLog(open) { log.hidden = !open; stateB.setAttribute("aria-expanded", String(open)); if (open) list.scrollTop = list.scrollHeight; }
  function add(cls, who, text) {
    none.hidden = true;
    const d = document.createElement("div"); d.className = "clm " + cls;
    const b = document.createElement("b"); b.textContent = who; d.append(b, document.createTextNode(text));
    const end = list.scrollHeight - list.scrollTop - list.clientHeight < 24;   // follow new lines only when already at the end
    list.append(d); if (end) list.scrollTop = list.scrollHeight; return d;
  }
  function ended(why) {
    cleanup(); C.phase = "ended"; remember(false);
    setState("ended"); stEl.textContent = "Call ended"; msg.textContent = why; msg.hidden = false;
    hang.textContent = "Close"; talk.disabled = true; who.hidden = true; lsw.disabled = false; showBar();
  }
  function cleanup() {
    const ws = C.ws; C.ws = null;
    if (ws) { ws.onclose = ws.onmessage = null; if (ws.readyState <= 1) ws.close(1000); }
    if (C.audio) C.audio.close();
    C.audio = null; C.busy = false; lvl.style.width = "0";
    talk.classList.remove("on");
  }
  const micReason = (e) => {
    const n = e && e.name;
    if (n === "NotAllowedError" || n === "SecurityError") return "The microphone was refused. Allow it for this site in the browser settings, then call again.";
    if (n === "NotFoundError") return "No microphone was found, so the call did not start.";
    if (n === "NotReadableError") return "The microphone is in use by another app, so the call did not start.";
    return "The microphone could not start (" + (n || "error") + ": " + (e && e.message || e) + ").";
  };
  // capture and playback: the dashboard's own synced copy of the voice repo's audio.js (repair R4; tools/sync_voice_audio.py)
  function loadAudio() {
    if (window.VoiceAudio) return Promise.resolve();
    return new Promise((ok, no) => {
      const s = document.createElement("script"); s.src = BASE + "/voice_audio.js";
      s.onload = () => window.VoiceAudio ? ok() : no(new Error(BASE + "/voice_audio.js loaded but defines no VoiceAudio."));
      s.onerror = () => { s.remove(); no(new Error("The dashboard could not load " + BASE + "/voice_audio.js, so the call did not start.")); };
      document.head.append(s);
    });
  }

  // ---- speaking: the same messages and barge-in as the standalone page
  function speechStart() {
    const A = C.audio;
    if (!A || !C.ws || A.capturing) return;
    if (A.playing() || C.busy) { A.stop(); C.barged = C.turn; }   // barge-in: silence at once; the server cancels the rest
    A.capturing = true; talk.classList.add("on"); setState("listening");
    C.ws.send(JSON.stringify({ type: "start" }));
    for (const b of A.takePreroll()) C.ws.send(b);
  }
  function speechEnd() {
    const A = C.audio;
    if (!A || !A.capturing) return;
    A.capturing = false; C.busy = true; talk.classList.remove("on"); setState("thinking");
    C.ws.send(JSON.stringify({ type: "end" }));
  }
  function onMessage(ev) {
    if (ev.data instanceof ArrayBuffer) { const p = C.pending; C.pending = null; if (p && p.turn > C.barged) C.audio.play(ev.data); return; }
    const m = JSON.parse(ev.data);
    if (m.type === "ready") { if (!m.model) throw new Error("voice call: the ready message names no model"); C.model = m.model; who.textContent = "Answering: " + m.model; who.classList.toggle("local", C.local); who.hidden = false;
      C.phase = "open"; setState("ready"); talk.disabled = false; }
    else if (m.type === "heard") { if (m.text) add("you", "You", m.text); C.claudeEl = null; }
    else if (m.type === "say") { C.turn = m.turn; C.pending = m; if (m.turn <= C.barged) return; setState("speaking");
      if (m.turn === C.pushedTurn) return;   // a pushed answer is already shown in its own bubble; its "say" is audio only
      if (!C.claudeEl || C.claudeEl.dataset.turn != m.turn) { C.claudeEl = add("claude", C.model, ""); C.claudeEl.dataset.turn = m.turn; }
      C.claudeEl.append(document.createTextNode((C.claudeEl.childNodes.length > 2 ? " " : "") + m.text)); }
    else if (m.type === "pushed") { C.busy = true; C.pushedTurn = m.turn; add("pushed", "Answer from " + m.name, m.text); }
    else if (m.type === "turn_end") { C.turn = m.turn; C.busy = false; C.claudeEl = null; if (!C.audio.capturing) setState(m.reason === "barged" ? "stopped" : "ready"); }
    else if (m.type === "error") { C.why = m.why; add("error", "Error", m.why); }
    else throw new Error("voice call: unknown message type " + JSON.stringify(m.type));
  }

  async function start() {
    const v = C.voice;
    if (v.error) { ended("The call cannot start: " + v.error); return; }
    const base = v.url;
    C.phase = "starting"; C.why = ""; C.model = null; who.hidden = true; C.local = !!C.pick; lsw.disabled = true; showPop(false); C.barged = C.turn = 0; C.pushedTurn = C.pending = C.claudeEl = null;
    list.querySelectorAll(".clm").forEach((e) => e.remove()); none.hidden = false;
    msg.hidden = true; hang.textContent = "Hang up"; talk.disabled = true; setState("starting"); showBar();
    try {
      const gone = () => C.phase !== "starting";   // hung up while starting: stop here
      await loadAudio();
      if (gone()) return;
      const a = C.audio = new window.VoiceAudio({ level: (rms) => { lvl.style.width = Math.min(100, rms * 600) + "%"; }, send: (b) => C.ws && C.ws.send(b), start: speechStart, end: speechEnd,
        // what the phone does to the call when the app is left (page hidden, sound stopped, microphone muted): the voice server records it
        note: (what, detail) => { if (C.ws && C.ws.readyState === 1) C.ws.send(JSON.stringify({ type: "client", what, detail: String(detail).slice(0, 200) }));
          if (what === "mic" && detail === "ended") add("error", "Error", "The phone ended the microphone. Hang up and call again."); } });
      a.mode = C.mode;
      if (!navigator.mediaDevices) throw new Error("The microphone needs this page over https, so the call did not start.");
      try { await a.open(); } catch (e) { if (gone()) { a.close(); return; } throw new Error(micReason(e)); }
      if (gone()) { a.close(); return; }
      let r;
      try { r = await fetch(base + "/token", { cache: "no-store", credentials: "omit" }); }
      catch (e) { throw new Error("The voice server did not answer. It may be starting: try again in a few seconds. If this stays, the server is down or refuses this page."); }
      const j = await r.json().catch(() => ({}));
      if (!r.ok || !j.token) throw new Error("The voice server refused the call: " + (j.why || "HTTP " + r.status) + ".");
      if (C.local) {   // never falls back to Claude
        if (!Array.isArray(j.models)) throw new Error("The voice server's token answer has no models list.");
        const mm = j.models.find((x) => x.id === C.pick.id);
        if (!mm) throw new Error("The local model " + C.pick.name + " is no longer on the PC, so the call did not start.");
        if (!mm.startable) throw new Error("The local model " + mm.name + " cannot start: " + mm.why);
      }
      if (gone()) return;
      const ws = C.ws = new WebSocket(base.replace(/^http/, "ws") + "/ws?token=" + encodeURIComponent(j.token) + (C.local ? "&model=local&file=" + encodeURIComponent(C.pick.id) : ""));
      ws.binaryType = "arraybuffer";
      ws.onmessage = onMessage;
      ws.onclose = (ev) => ended(C.why ? "The call ended: " + C.why : ev.code === 1000 ? "The voice server ended the call." : "The call dropped (connection closed, code " + ev.code + ").");
      remember(true);
    } catch (e) { if (C.phase === "starting") ended(e.message); else throw e; }
  }

  // ---- controls
  window.addEventListener("voicestate", (ev) => {
    const v = ev.detail && ev.detail.voice;
    C.voice = v && (v.url || v.error) ? v : null;
    btn.hidden = !C.voice && C.phase !== "open" && C.phase !== "starting";
    lsw.hidden = btn.hidden;
    roomy();
  });
  // the model selector: the list is fetched each time it opens (one token request; an unused token expires), nothing hard-coded
  function showPop(open) { pop.hidden = !open; lsw.setAttribute("aria-expanded", String(open)); }
  function pick(m) { C.pick = m; $("localsw-t").textContent = m ? m.name : "Claude"; lsw.classList.toggle("local", !!m);
    lsw.title = "Answering model: " + (m ? m.name : "Claude"); lsw.setAttribute("aria-label", lsw.title); showPop(false); }
  function popItem(label, why, checked, disabled, onclick) {
    const b = document.createElement("button"); b.type = "button"; b.setAttribute("role", "radio"); b.setAttribute("aria-checked", String(checked)); b.disabled = disabled;
    b.append(document.createTextNode(label));
    if (why) { const w = document.createElement("span"); w.className = "mp-why"; w.textContent = why; b.append(w); }
    b.addEventListener("click", onclick); return b;
  }
  function popText(cls, text) { const p = document.createElement("p"); p.className = cls; p.textContent = text; return p; }
  async function openPop() {
    pop.replaceChildren(popText("mp-t", "Answering model"), popItem("Claude", "", !C.pick, false, () => pick(null)), popText("mp-t", "Looking for local models..."));
    showPop(true);
    try {
      const r = await fetch(C.voice.url + "/token", { cache: "no-store", credentials: "omit" }).catch(() => { throw new Error("The voice server did not answer, so the local models are unknown."); });
      const j = await r.json().catch(() => ({}));
      if (!r.ok || !Array.isArray(j.models)) throw new Error("The voice server gave no models list: " + (j.why || "HTTP " + r.status) + ".");
      if (pop.hidden) return;
      const items = j.models.map((m) => popItem(m.name + " \u00B7 " + Number(m.size_gb).toFixed(1) + " GB", m.startable ? "" : m.why, !!C.pick && C.pick.id === m.id, !m.startable, () => pick({ id: m.id, name: m.name })));
      pop.replaceChildren(popText("mp-t", "Answering model"), popItem("Claude", "", !C.pick, false, () => pick(null)), ...items);
    } catch (e) { pop.replaceChildren(popText("mp-t", "Answering model"), popItem("Claude", "", !C.pick, false, () => pick(null)), popText("mp-err", e.message)); }
  }
  lsw.addEventListener("click", () => { if (lsw.disabled) return; if (pop.hidden) openPop(); else showPop(false); });
  document.addEventListener("click", (e) => { if (!pop.hidden && !pop.contains(e.target) && !lsw.contains(e.target)) showPop(false); });
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") showPop(false); });
  btn.addEventListener("click", () => { if (C.phase === "starting" || C.phase === "open") showLog(log.hidden); else start(); });
  hang.addEventListener("click", () => {
    if (C.phase === "ended") { closeBar(); return; }
    ended("You hung up.");   // closes the socket (code 1000) and the microphone at once; the server then frees the call
  });
  stateB.addEventListener("click", () => showLog(log.hidden));
  $("cl-x").addEventListener("click", () => showLog(false));
  openB.addEventListener("click", () => {
    C.mode = C.mode === "open" ? "ptt" : "open"; if (C.audio) C.audio.mode = C.mode;
    openB.setAttribute("aria-pressed", String(C.mode === "open"));
    talk.textContent = C.mode === "open" ? "Open mic: just speak" : "Hold to talk";
    if (C.mode === "ptt") speechEnd();
  });
  talk.addEventListener("pointerdown", (e) => { if (C.mode === "ptt" && C.ws) { talk.setPointerCapture(e.pointerId); speechStart(); } });
  talk.addEventListener("pointerup", () => { if (C.mode === "ptt") speechEnd(); });
  talk.addEventListener("pointercancel", () => { if (C.mode === "ptt") speechEnd(); });
  for (const el of [bar, log]) el.addEventListener("touchstart", (e) => e.stopPropagation(), { passive: true });   // no tab swipe from the call
  let was = false;
  try { was = sessionStorage.getItem(KEY) === "1"; } catch (e) {}
  if (was) ended("The page reloaded, so the call ended.");
  // ---- the voice connector card on the Map (Python's renderConn): a new Claude connection waits for Approve here; the connector never sees this page.
  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const clock = (t) => t ? new Date(t * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "–";
  const ago = (s) => { if (s < 45) return "just now"; if (s < 3570) return `${Math.max(1, Math.round(s / 60))} min ago`; if (s < 86400) return `${Math.round(s / 3600)} h ago`; const d = Math.round(s / 86400); return `${d} day${d > 1 ? "s" : ""} ago`; };
  const box = $("conn"); let memo = null, last = null, connLink = null;
  const setHTML = (h) => { if (memo !== h) { memo = h; box.innerHTML = h; } };
  let toastTimer = 0;
  const toast = (t) => { const el = $("toast"); if (!el) { console.warn("voice add-on: " + t); return; } el.textContent = t; el.hidden = false; clearTimeout(toastTimer); toastTimer = setTimeout(() => { el.hidden = true; }, 3200); };
  const ask = (title, body, yes) => new Promise((resolve) => {
    const d = $("vconfirm");
    $("vcf-title").textContent = title; $("vcf-body").textContent = body;
    const y = $("vcf-yes"); y.textContent = yes;
    const done = (v) => { d.close(); y.onclick = $("vcf-no").onclick = d.oncancel = null; resolve(v); };
    y.onclick = () => done(true); $("vcf-no").onclick = () => done(false);
    d.oncancel = (e) => { e.preventDefault(); done(false); };
    d.onclick = (e) => { if (e.target === d) done(false); };   // tap outside = cancel
    d.showModal();
  });
  // #connect=CODE: the sign-in page's "Approve on this device" link. The page has already turned the address into #map by the time this
  // script runs, so the code is read from the address the page was opened with (and from later hashchange events).
  function connFromHash(h) {
    const m = /^connect=([A-Za-z]{4})$/.exec(h);
    const t = document.querySelector('.tab[data-go="map"]'); if (t) t.click();
    connLink = m ? { code: m[1].toUpperCase(), s: "new", t: Date.now(), n: 0 } : { code: "", s: "bad", t: Date.now() };
  }
  async function connCheck(p) {
    const L = connLink;
    L.s = "checking"; L.req = p.req_id;
    let d = {};
    try {
      const r = await fetch("/api/connector/check", { method: "POST", headers: { "Content-Type": "application/json", "X-Requested-By": "jobs-dashboard" },
        body: JSON.stringify({ req_id: p.req_id, code: L.code }) });
      d = await r.json().catch(() => ({}));
    } catch (e) { d = { why: "Couldn't reach the PC." }; }
    if (connLink !== L) return;
    L.s = d.ok && d.match ? "match" : d.bound === false ? "unbound" : "nomatch"; L.why = d.why || "";
    if (last) renderConn(last);
  }
  function connVis() {   // the connected panel shows with the Sessions view only; a pending approval and the answer to a #connect= link show in both views
    box.classList.toggle("off", !box.classList.contains("pend") && !box.classList.contains("lnk") && !(window.mapSessions && window.mapSessions.on()));
  }
  function renderConn(st) {
    const c = st.connector || {}, p = c.pending, k = c.connected;
    if (c.error) { box.classList.remove("pend", "lnk"); box.classList.remove("off"); setHTML(`<div class="cx">Voice connector: ${esc(c.error)}</div>`); return; }
    const a = c.act || {}, pend = p && p.t_expires > st.t;   // "Voice may act": off until the user turns it on; kept across restarts
    const L = connLink;
    if (L && L.req && (!pend || p.req_id !== L.req)) connLink = null;   // the request it was for has ended (approved, refused or expired)
    else if (L && L.s === "new" && pend) connCheck(p);
    else if (L && (L.s === "none" || L.s === "bad") && Date.now() - L.t > 60000) connLink = null;
    else if (L && L.s === "new" && ++L.n >= 2) L.s = "none";   // two status answers without a waiting request (the first may predate the link)
    const lk = connLink;
    const linkNote = !lk ? "" : lk.s === "none" ? `No Claude sign-in is waiting on the PC; the code ${esc(lk.code)} from the link was not filled in.`
      : lk.s === "bad" ? "The link carried no 4-letter code; nothing was filled in."
      : lk.s === "unbound" ? `${esc(lk.why)} Nothing was filled in.`
      : lk.s === "nomatch" ? `The code ${esc(lk.code)} from the link is not this sign-in's code (${esc(lk.why || "no answer")}); nothing was filled in.` : "";
    box.classList.toggle("lnk", !!linkNote);   // the answer to a #connect= link shows in both views, like a pending approval
    const note = linkNote ? `<div class="hint cnote" role="status">${linkNote}</div>` : "";
    const actRow = (k || a.on || pend) ? `<div class="cb crow"><span class="cx" id="connActLbl">Voice may act` +
      `<span class="hint">${a.on ? `On since ${esc(clock(a.t))}, by ${esc(a.by || "?")} (a label, not proof). Messages to sessions after a spoken yes.` : "Off: voice chat can only read. Anything that can open this dashboard (this PC, the tailnet) can turn it on; the public address cannot."}</span></span>` +
      `<button type="button" class="swbtn" role="switch" aria-checked="${a.on ? "true" : "false"}" aria-labelledby="connActLbl" data-conn="act"></button></div>` : "";
    const q = c.answer_by_voice || {};   // "Answer by voice": while on and a call or voice chat is there, a session's question waits up to 2 minutes for voice before its selector shows
    const voiceRow = (k || a.on || q.on || pend) ? `<div class="cb crow"><span class="cx" id="connVqLbl">Answer by voice` +
      `<span class="hint">${q.on ? `${q.t ? `On since ${esc(clock(q.t))}, by ${esc(q.by || "?")} (a label, not proof).` : "On by default."} In a call, or within 5 minutes of a voice chat using the connector, a question waits 2 minutes for a spoken answer, then shows in the app.` : "Off: questions show in the app at once."}</span></span>` +
      `<button type="button" class="swbtn" role="switch" aria-checked="${q.on ? "true" : "false"}" aria-labelledby="connVqLbl" data-conn="answer-by-voice"></button></div>` : "";
    const tq = c.answer_by_tap || {};   // "Answer by tap": while on, a session's question waits on the dashboard for a tap before its selector shows
    const tapRow = (k || a.on || q.on || tq.on || pend) ? `<div class="cb crow"><span class="cx" id="connTqLbl">Answer by tap` +
      `<span class="hint">${tq.on ? `On since ${esc(clock(tq.t))}, by ${esc(tq.by || "?")} (a label, not proof). A question waits on this page for a tap (10 minutes unless set otherwise), then shows in the app.` : "Off: a question is not held for a tap."}</span></span>` +
      `<button type="button" class="swbtn" role="switch" aria-checked="${tq.on ? "true" : "false"}" aria-labelledby="connTqLbl" data-conn="answer-by-tap"></button></div>` : "";
    if (pend) {
      box.classList.add("pend");
      connVis();
      const fill = lk && lk.s === "match";
      setHTML(`<div class="cx">New Claude connection waiting</div>` + (fill
        ? `<div class="hint">${esc(p.client_name || "Claude")} asked <span id="connAge"></span> ago. Once approved, Claude reads the workstation's state; it can message sessions only while Voice may act is on.</div>` +
          `<div class="cx cwarn">Approve only if you started connecting Claude on this device just now.</div>`
        : `<div class="hint">Type the 4 letters on your Claude sign-in page. Once approved, Claude reads the workstation's state; it can message sessions only while Voice may act is on.</div>`) + note +
        `<div class="cb"><input id="connCode" maxlength="4" autocomplete="off" autocapitalize="characters" spellcheck="false" aria-label="Code from the Claude sign-in page" placeholder="Code"${fill ? ` value="${esc(lk.code)}"` : ""}>` +
        `<button type="button" data-conn="approve" data-req="${esc(p.req_id)}">Approve</button>` +
        `<button type="button" data-conn="refuse" data-req="${esc(p.req_id)}">Refuse</button></div>` + actRow + voiceRow + tapRow);
      if (fill) {
        const age = $("connAge"), s = Math.max(0, Math.round(st.t - (p.t_created || st.t)));
        if (age) age.textContent = s < 120 ? s + " s" : Math.round(s / 60) + " min";
        if (!lk.shown) { lk.shown = true; box.scrollIntoView({ block: "center" }); }   // no focus on Approve (an Enter must not approve)
      }
      return;
    }
    box.classList.remove("pend");
    connVis();
    const lf = c.last_file;
    setHTML(note + (k ? `<div class="cb crow"><span class="cx">Claude connected since ${esc(clock(k.approved_t))}</span>` +
      `<button type="button" data-conn="disconnect">Disconnect</button></div>` : "") +
      (lf && lf.path ? `<div class="hint">last file fetched: ${esc(lf.path)}, ${ago(Math.max(0, st.t - lf.t))}</div>` : "") + actRow + voiceRow + tapRow);
  }
  box.addEventListener("click", async (ev) => {
    const b = ev.target.closest("[data-conn]");
    if (!b) return;
    const act = b.dataset.conn, isSwitch = act === "act" || act === "answer-by-voice" || act === "answer-by-tap", on = isSwitch ? b.getAttribute("aria-checked") !== "true" : null;
    if (on && act === "act" && !(await ask("Let voice chat message sessions?", "Voice chat may then send a message to one session, after reading it back and hearing yes. At most 6 messages per 10 minutes.", "Turn on"))) return;
    box.querySelectorAll("button").forEach((x) => { x.disabled = true; });
    try {
      let token;   // turning the switch on needs a one-use token, as a Chat reply does
      if (on) { const t = await fetch("/api/nudge-template", { cache: "no-store" }); token = t.ok ? (await t.json()).token : ""; }
      const r = await fetch(`/api/connector/${act}`, { method: "POST", headers: { "Content-Type": "application/json", "X-Requested-By": "jobs-dashboard" },
        body: JSON.stringify(isSwitch ? (on ? { on, token } : { on }) : b.dataset.req ? { req_id: b.dataset.req, ...(act === "approve" ? { code: ($("connCode") || {}).value || "" } : {}) } : {}) });
      const d = await r.json().catch(() => ({}));
      if (d.ok && isSwitch) b.setAttribute("aria-checked", String(on));
      const lk = connLink, base = ((last && last.connector) || {}).base;
      // any Approve in a window that arrived by the link (filled or typed) returns it to the waiting page, which goes on to Claude
      if (act === "approve" && d.ok && lk && lk.req === b.dataset.req && /^https:\/\/[A-Za-z0-9.-]+(:[0-9]+)?$/.test(base || "")) {
        connLink = null;   // the same window goes back to the connector's waiting page, which sends it on to Claude
        location.assign(`${base}/authorize/wait?req=${encodeURIComponent(b.dataset.req)}`);
        return;
      }
      if (act === "refuse" && d.ok) connLink = null;
      toast(d.ok ? ({ approve: "Approved", refuse: "Refused", disconnect: "Disconnected", act: on ? "Voice may message sessions" : "Voice can only read", "answer-by-voice": on ? "Questions wait for voice" : "Questions show in the app", "answer-by-tap": on ? "Questions wait for a tap" : "Questions are not held for a tap" })[act] : d.why || "Not done");
    } catch (e) { toast("Couldn't reach the PC"); }
    box.querySelectorAll("button").forEach((x) => { x.disabled = false; });
  });
  try { const nav = performance.getEntriesByType("navigation")[0], h = nav && new URL(nav.name).hash.slice(1); if (h && /^connect=/.test(h)) connFromHash(h); } catch (e) { console.error(e); }
  window.addEventListener("hashchange", (ev) => { const h = new URL(ev.newURL).hash.slice(1); if (/^connect=/.test(h)) { connFromHash(h); if (last) renderConn(last); } });

  // ---- the poll: the add-on's server answers {t, voice, connector}; a server that does not answer shows on the call button, not nowhere
  async function poll() {
    let st;
    try {
      const r = await fetch(BASE + "/api/state", { cache: "no-store" });
      if (!r.ok) throw new Error("HTTP " + r.status);
      st = await r.json();
      if (typeof st.t !== "number") throw new Error("no time in the answer");
    } catch (e) {
      window.dispatchEvent(new CustomEvent("voicestate", { detail: { voice: { error: "The voice add-on's server did not answer (" + (e && e.message || e) + "). It may be starting: try again in a few seconds." } } }));
      return;
    }
    last = st;
    window.dispatchEvent(new CustomEvent("voicestate", { detail: { voice: st.voice } }));
    renderConn(st);
  }
  poll(); setInterval(poll, 4000);
})();
