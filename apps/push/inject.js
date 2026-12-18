// Loaded by the dashboard page after start (app.toml: inject). Adds the bell to the header and the panel that turns notifications
// on and off, picks what to be told about, sends a test and snoozes. Runs with the dashboard's rights; it talks to this add-on's
// own server through /apps/push/api/*. (Python's page has the same bell and panel; here they are built by the add-on.)
(function () {
  "use strict";
  const h = location.hostname;
  if (!(/^https?:$/.test(location.protocol) && (["localhost", "127.0.0.1"].includes(h) || h.endsWith(".ts.net")) &&
        "serviceWorker" in navigator && "PushManager" in window && "Notification" in window)) return;
  if (document.getElementById("pushapp-bell")) return;
  const API = "/apps/push/api/", SCOPE = "/apps/push/";
  // Python's list also offers "A project target slips" (`project`); this add-on has no source for that event, so it offers no switch that does
  // nothing (plan/scope.md P6). It adds "Upstream news".
  const KINDS = [
    ["finished", "An agent finishes"], ["needs_you", "An agent needs me"], ["job", "A job fails, or a long one ends"],
    ["idle", "The PC is idle"], ["collision", "Agents edit the same project"], ["pr", "Pull requests and CI"],
    ["question", "Open questions"], ["sched", "A scheduled task fails"], ["upstream", "Upstream news"],
  ];

  const css = document.createElement("style");
  css.textContent = `
#pushapp-bell { position: relative; display: inline-flex; align-items: center; justify-content: center; width: 36px; height: 36px; padding: 0;
  border-radius: 999px; background: var(--panel); color: var(--muted); border: 1px solid var(--line); cursor: pointer; z-index: 1; }
#pushapp-bell svg { width: 18px; height: 18px; }
#pushapp-bell.on { color: var(--accent); border-color: var(--accent); }
#pushapp-bell.on::after { content: ""; position: absolute; top: 6px; right: 7px; width: 7px; height: 7px; border-radius: 50%; background: var(--ok); box-shadow: 0 0 0 2px var(--panel); }
#pushapp-bell::before { content: ""; position: absolute; inset: -1px -7px -9px; }   /* the phone bell takes taps on 46 x 46: down and sideways, not up into the tab row */
#pushapp-panel { position: fixed; right: max(16px, env(safe-area-inset-right, 0px)); top: var(--ptop, 56px); z-index: 20; width: min(340px, calc(100vw - 32px));
  background: var(--panel); color: var(--ink); border: 1px solid var(--line); border-radius: 14px; padding: 14px; display: grid; gap: 10px; box-shadow: 0 12px 40px rgba(0,0,0,.22); }
#pushapp-panel[hidden] { display: none; }
#pushapp-panel h3 { margin: 0; font-family: var(--f-display); font-size: 1rem; }
#pushapp-panel .prow { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
#pushapp-panel .pstate { font-size: 0.86rem; font-weight: 600; }
#pushapp-panel .pstate.on { color: var(--ok); } #pushapp-panel .pstate.blocked { color: var(--bad); }
#pushapp-panel .hint { font-size: 0.82rem; color: var(--muted); }
#pushapp-panel button { min-height: 36px; padding: 0 12px; border-radius: 10px; border: 1px solid var(--line); background: var(--soft); color: var(--ink); cursor: pointer; }
#pushapp-panel button:disabled { opacity: .5; cursor: default; }
#pushapp-panel fieldset { border: 1px solid var(--line); border-radius: 10px; margin: 0; padding: 8px 10px; display: grid; gap: 2px; min-width: 0; }
#pushapp-panel fieldset[hidden], #pushapp-panel .prow[hidden], #pushapp-panel details[hidden], #pushapp-panel button[hidden] { display: none; }
#pushapp-panel legend { font-size: 11px; text-transform: uppercase; letter-spacing: 0.07em; color: var(--muted); font-weight: 600; padding: 0 4px; }
#pushapp-panel label { display: flex; align-items: center; gap: 8px; min-height: 32px; font-size: 0.88rem; }
#pushapp-panel input[type="checkbox"] { width: 18px; height: 18px; accent-color: var(--accent); }
#pushapp-panel pre { margin: 0; white-space: pre-wrap; word-break: break-word; font-size: 0.78rem; }
#pushapp-bk { display: none; }
#pushapp-panel .sheetclose { display: none; }
/* a bell panel is a bottom sheet over a dimmed page on a phone, as the Python dashboard's */
@media (max-width: 599px) {
  #pushapp-bell { width: 32px; height: 36px; }
  #pushapp-bk:not([hidden]) { display: block; position: fixed; inset: 0; background: rgba(10, 14, 20, 0.45); z-index: 25; }
  #pushapp-panel { top: auto; left: 0; right: 0; bottom: 0; width: auto; max-height: 85vh; overflow: auto; border-radius: 18px 18px 0 0; z-index: 30;
    padding: 10px 16px calc(16px + env(safe-area-inset-bottom, 0px)); box-shadow: 0 -10px 40px rgba(0, 0, 0, 0.25); animation: pushapp-sheetup 0.22s ease-out; }
  #pushapp-panel::before { content: ""; width: 38px; height: 4px; border-radius: 2px; background: var(--line); justify-self: center; margin-bottom: 4px; }
  #pushapp-panel .sheetclose { display: inline-flex; justify-content: center; min-height: 44px; }
}
@keyframes pushapp-sheetup { from { transform: translateY(24px); opacity: 0; } to { transform: none; opacity: 1; } }
body.oncall #pushapp-panel { bottom: var(--callh); }`;
  document.head.append(css);

  const bell = document.createElement("button");
  bell.type = "button"; bell.id = "pushapp-bell"; bell.title = "Notifications"; bell.setAttribute("aria-label", "Notifications");
  bell.setAttribute("aria-expanded", "false"); bell.setAttribute("aria-controls", "pushapp-panel");
  bell.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 9a6 6 0 0 1 12 0c0 6 2 7.5 2 7.5H4S6 15 6 9z"/><path d="M10 20a2 2 0 0 0 4 0"/></svg>';
  const live = document.getElementById("live");
  const hdr = (live && live.parentNode) || document.querySelector(".topright");
  if (!hdr) throw new Error("push add-on: the header (.topright) is not on the page, so the bell has no place");
  hdr.insertBefore(bell, live || null);

  const panel = document.createElement("div");
  panel.id = "pushapp-panel"; panel.hidden = true; panel.setAttribute("role", "dialog"); panel.setAttribute("aria-label", "Notification settings");
  panel.innerHTML = `<h3>Notifications</h3>
  <div class="prow"><span class="pstate" id="pa-state">Checking…</span></div>
  <div class="hint" id="pa-note"></div>
  <details id="pa-det" hidden><summary>Details</summary><pre id="pa-detpre"></pre></details>
  <div class="prow"><button type="button" id="pa-btn" disabled>Enable</button><button type="button" id="pa-test" hidden>Send test</button></div>
  <fieldset id="pa-kinds" hidden><legend>Notify me when</legend>${KINDS.map(([k, t]) => `<label><input type="checkbox" data-kind="${k}"> ${t}</label>`).join("")}</fieldset>
  <div class="prow" id="pa-snoozerow" hidden><span class="hint" id="pa-snooze"></span><button type="button" id="pa-unsnooze">Clear snooze</button></div>
  <div class="hint">On Android: Chrome menu → Add to Home screen, then open the dashboard from there.</div>
  <button type="button" class="sheetclose" id="pa-close">Done</button>`;
  const bk = document.createElement("div"); bk.id = "pushapp-bk"; bk.hidden = true;
  document.body.append(bk, panel);
  const $ = (id) => document.getElementById(id);
  const pstate = $("pa-state"), pnote = $("pa-note"), pbtn = $("pa-btn"), ptest = $("pa-test"), kinds = $("pa-kinds");
  const boxes = [...kinds.querySelectorAll("input[data-kind]")];

  const api = async (path, body) => {
    const r = await fetch(API + path, { method: "POST", headers: { "Content-Type": "application/json", "X-Requested-By": "jobs-dashboard" }, body: JSON.stringify(body) });
    const text = await r.text();
    let j = {}; try { j = JSON.parse(text); } catch (e) {}
    if (!r.ok && !("status" in j)) throw Object.assign(new Error(text || "HTTP " + r.status), { status: r.status });
    return j;
  };
  const label = () => {
    const ua = navigator.userAgent;
    const os = /Android/.test(ua) ? "Android" : /iPhone|iPad/.test(ua) ? "iOS" : /Windows/.test(ua) ? "Windows" : /Mac/.test(ua) ? "Mac" : /Linux/.test(ua) ? "Linux" : "device";
    const br = /Edg\//.test(ua) ? "Edge" : /Firefox/.test(ua) ? "Firefox" : /Chrome|CriOS/.test(ua) ? "Chrome" : /Safari/.test(ua) ? "Safari" : "browser";
    return os + " " + br;
  };
  const keyBytes = (s) => Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (s.length % 4)) % 4)), (c) => c.charCodeAt(0));
  const getSub = async () => { const r = await navigator.serviceWorker.getRegistration(SCOPE); return r ? r.pushManager.getSubscription() : null; };
  const clock = (t) => new Date(t * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  let sub = null, info = null, busy = false, lastRaw = "";

  const rawOf = (e) => String((e && ((e.name ? e.name + ": " : "") + (e.message || ""))) || e);
  const friendly = (e) => {
    const raw = lastRaw = rawOf(e);
    if (Notification.permission === "denied" || (e && e.name === "NotAllowedError") || /permission|denied|blocked/i.test(raw)) return "Notifications are blocked for this site. Allow them in Chrome's site settings.";
    if (/Failed to fetch|NetworkError|HTTP 5/i.test(raw)) return "Can't reach the server right now. Try again.";
    return "Couldn't turn on notifications. Try again.";
  };
  function paint(msg) {
    const blocked = Notification.permission === "denied", on = !!(sub && info);
    bell.classList.toggle("on", on);
    pstate.textContent = blocked ? "Blocked" : on ? "On" : "Off";
    pstate.className = "pstate" + (blocked ? " blocked" : on ? " on" : "");
    pnote.textContent = msg || (blocked ? "Notifications are blocked for this site. Allow them in Chrome's site settings." : on ? (info.label ? "This device: " + info.label : "") : "Get a notification when an agent finishes or needs you, or a job ends.");
    $("pa-det").hidden = !(msg && lastRaw); $("pa-detpre").textContent = lastRaw;
    pbtn.textContent = on ? "Disable" : "Enable";
    pbtn.disabled = busy || (blocked && !on);
    ptest.hidden = !on; ptest.disabled = busy;
    kinds.hidden = !on;
    if (on) boxes.forEach((b) => { b.checked = info.kinds.includes(b.dataset.kind); });
    const left = on && info.snooze_until ? info.snooze_until - Date.now() / 1000 : 0;
    $("pa-snoozerow").hidden = !(left > 0);
    if (left > 0) $("pa-snooze").textContent = "Snoozed until " + clock(info.snooze_until);
  }
  async function refresh() {
    try {
      sub = await getSub(); info = null;
      if (sub) {
        try { info = await api("status", { endpoint: sub.endpoint }); }
        catch (e) { if (e.status === 404) info = await api("subscribe", { subscription: sub.toJSON(), label: label() }); else throw e; }
      }
      paint();
    } catch (e) { lastRaw = rawOf(e); paint("Can't reach the server right now. Try again."); }
  }
  // `navigator.serviceWorker.ready` resolves only for a worker whose scope covers this page (`/`), and this worker's scope is /apps/push/:
  // wait for the registration's own worker to become active instead (a stuck worker is an error after 20 s, not a button that never finishes)
  function activated(reg) {
    const w = reg.installing || reg.waiting || reg.active;
    if (!w) return Promise.reject(new Error("the push worker did not register"));
    if (w.state === "activated") return Promise.resolve();
    return new Promise((ok, no) => {
      const t = setTimeout(() => no(new Error("the push worker did not activate in 20 s (state " + w.state + ")")), 20000);
      w.addEventListener("statechange", () => {
        if (w.state === "activated") { clearTimeout(t); ok(); }
        else if (w.state === "redundant") { clearTimeout(t); no(new Error("the push worker became redundant")); }
      });
    });
  }
  async function enable() {
    if (await Notification.requestPermission() !== "granted") return paint();
    const reg = await navigator.serviceWorker.register(SCOPE + "sw.js", { scope: SCOPE });
    await activated(reg);
    const key = (await (await fetch(API + "key")).json()).key;
    let s = await reg.pushManager.getSubscription();
    if (s && s.options && s.options.applicationServerKey && btoa(String.fromCharCode(...new Uint8Array(s.options.applicationServerKey))) !== btoa(String.fromCharCode(...keyBytes(key)))) { await s.unsubscribe(); s = null; }
    s = s || await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(key) });
    info = await api("subscribe", { subscription: s.toJSON(), label: label(), kinds: boxes.map((b) => b.dataset.kind) });
    sub = s;
  }
  async function disable() {
    const s = sub;
    if (s) { try { await api("unsubscribe", { endpoint: s.endpoint }); } catch (e) {} await s.unsubscribe(); }
    sub = null; info = null;
  }
  const run = async (fn) => {
    busy = true; lastRaw = ""; paint();
    try { await fn(); paint(); } catch (e) { paint(friendly(e)); } finally { busy = false; paint(pnote.textContent); }
  };
  pbtn.onclick = () => run(() => (sub && info ? disable() : enable()));
  ptest.onclick = async () => {
    busy = true; ptest.disabled = true; lastRaw = ""; pnote.textContent = "Sending…";
    try {
      const r = await api("test", { endpoint: sub.endpoint });
      if (!r.ok) lastRaw = "The push service answered " + (r.status ?? "nothing");
      pnote.textContent = r.ok ? "Test sent. It should arrive in a moment." : "The test didn't go through. Try again.";
    } catch (e) { pnote.textContent = friendly(e); }
    $("pa-det").hidden = !lastRaw; $("pa-detpre").textContent = lastRaw;
    busy = false; ptest.disabled = false;
  };
  boxes.forEach((b) => { b.onchange = async () => {
    const want = boxes.filter((x) => x.checked).map((x) => x.dataset.kind);
    try { info = Object.assign(info, await api("prefs", { endpoint: sub.endpoint, kinds: want })); } catch (e) { pnote.textContent = friendly(e); }
    paint(pnote.textContent);
  }; });
  $("pa-unsnooze").onclick = async () => { try { info = Object.assign(info, await api("snooze", { endpoint: sub.endpoint, minutes: 0 })); } catch (e) {} paint(); };
  const toggle = (open) => {
    if (open) { const hd = document.querySelector(".top, .hdr"); if (hd) panel.style.setProperty("--ptop", Math.round(hd.getBoundingClientRect().bottom + 6) + "px"); }
    panel.hidden = !open; bk.hidden = !open; bell.setAttribute("aria-expanded", String(open)); if (open) refresh();
  };
  $("pa-close").onclick = () => { toggle(false); bell.focus(); };
  bell.onclick = (ev) => { ev.stopPropagation(); toggle(panel.hidden); };
  document.addEventListener("click", (ev) => { if (!panel.hidden && !panel.contains(ev.target) && !bell.contains(ev.target)) toggle(false); });
  document.addEventListener("keydown", (ev) => { if (ev.key === "Escape" && !panel.hidden) { toggle(false); bell.focus(); } });
  // A notification click on an open page: the worker asks it to go to the link (a same-hash navigation fires no hashchange).
  navigator.serviceWorker.addEventListener("message", (ev) => {
    if (!ev.data || ev.data.type !== "route" || !ev.data.url) return;
    const u = new URL(ev.data.url, location.href);
    history.replaceState(null, "", u.pathname + u.search + u.hash);
    window.dispatchEvent(new HashChangeEvent("hashchange"));
  });
  refresh();  // paints the bell state; also re-registers a subscription the server has forgotten
})();
