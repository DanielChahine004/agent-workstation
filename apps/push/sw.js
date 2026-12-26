// Service worker of the push add-on: shows Web Push notifications and handles their buttons. Served at /apps/push/sw.js.
// (Python's /sw.js also keeps an offline copy of the dashboard; that part is not in this add-on.)
"use strict";

const POST = { method: "POST", headers: { "Content-Type": "application/json", "X-Requested-By": "jobs-dashboard" } };
const API = "/apps/push/api/";
const b64uToBytes = (s) => Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (s.length % 4)) % 4)), (c) => c.charCodeAt(0));

self.addEventListener("install", (e) => e.waitUntil(self.skipWaiting()));
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("push", (e) => {
  let p = {};
  try { p = e.data ? e.data.json() : {}; } catch (err) { p = { body: e.data ? e.data.text() : "" }; }
  const kind = p.kind || "";
  const actions = [];
  if ((kind === "finished" || kind === "needs_you") && p.open_url) actions.push({ action: "claude", title: "Open in Claude" });
  if (kind === "job" && p.open_url) actions.push({ action: "claude", title: "Open session" });   // the session that ran it
  if (kind === "job") actions.push({ action: "log", title: "Show log" });
  if (kind === "pr" && p.open_url) actions.push({ action: "github", title: "Open on GitHub" });
  if (kind === "question" && p.open_url) actions.push({ action: "dash", title: "Show on dashboard" });
  actions.push({ action: "snooze", title: "Snooze 1h" });
  e.waitUntil(self.registration.showNotification(p.title || "Workstation", {
    body: p.body || "", tag: p.tag || "workstation", data: p, icon: "/icon-192.png", badge: "/apps/push/badge.png",
    renotify: true, requireInteraction: kind === "needs_you", actions,
  }));
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const p = e.notification.data || {};
  e.waitUntil((async () => {
    if (e.action === "claude" && p.open_url) return self.clients.openWindow(p.open_url);
    // a pull-request notification goes to the PR itself (opens the GitHub app on Android when installed)
    if (p.kind === "pr" && p.open_url && e.action !== "snooze") return self.clients.openWindow(p.open_url);
    // a VPN notification goes to the sign-in page, when one is configured
    if (p.kind === "vpn" && p.open_url && e.action !== "snooze") return self.clients.openWindow(p.open_url);
    // a question notification goes to the agent's session (answer in its session); "Show on dashboard" goes to the panel
    if (p.kind === "question" && p.open_url && e.action !== "snooze" && e.action !== "dash") return self.clients.openWindow(p.open_url);
    if (e.action === "snooze") {
      const sub = await self.registration.pushManager.getSubscription();
      if (sub) await fetch(API + "snooze", { ...POST, body: JSON.stringify({ endpoint: sub.endpoint, minutes: 60 }) });
      return;
    }
    const url = e.action === "log" && p.job ? `/#job-${p.job}&log=1` : (p.url || "/");
    const open = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    const c = open.find((w) => new URL(w.url).origin === self.location.origin);
    if (!c) return self.clients.openWindow(url);
    try { await c.focus(); } catch (err) {}
    try { await c.navigate(url); } catch (err) {}
    c.postMessage({ type: "route", url }); // same-hash navigations fire no hashchange
  })());
});

// The browser replaced the subscription (expired, or keys rotated): subscribe again and tell the server,
// which moves the old subscription's settings over.
self.addEventListener("pushsubscriptionchange", (e) => {
  e.waitUntil((async () => {
    const key = (await (await fetch(API + "key")).json()).key;
    const sub = await self.registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: b64uToBytes(key) });
    const old = e.oldSubscription && e.oldSubscription.endpoint;
    await fetch(API + "subscribe", { ...POST, body: JSON.stringify({ subscription: sub.toJSON(), old_endpoint: old || undefined }) });
  })());
});
