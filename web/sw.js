// Service worker of the Workstation dashboard core: the offline copy. (Web Push is the push app, apps/push/sw.js, registered at its own scope.)
// Offline copy: the page, its scripts, icons, the Apps tab's lists and their preview images are stored when the worker is
// installed (so one visit is enough).
// Shell (SHELL: the page and its script): stale-while-revalidate. The stored copy is answered at once, so a slow link
// costs no round trip at start; a live fetch (If-None-Match, so a 304 when nothing changed) follows and replaces the stored
// copy. A new build is therefore stored after the visit that finds it, and the page's own build check (web_ver in the status
// answer) reloads once; a page request that finds that fetch still running waits for it (up to 3 s), so the reload gets the
// new build.
// Own files (/app-file/, an apps.json entry with "file"): each marked offline is stored when the Apps list is refreshed, in a
// cache of their own, asked again with its ETag, and dropped when the list no longer names it. A file gone from the PC (410)
// keeps opening from that copy.
// First status (FIRST_STATUS): asked for when a navigation to the page starts, handed to that page's first request, never stored.
// Fonts (/fonts/): stored on first use, then answered from the store (the name changes if the file does).
// The rest (icons, Apps lists, previews): fetched live as before (network first) and the stored copy follows. When the
// PC can't be reached (no connection, no answer within 4 s, or a 5xx from Tailscale in front of a stopped service), the
// stored copy is served, marked X-Stored-Copy; everything else (jobs, agents, metrics) shows as not reachable.
"use strict";

const KEEP_CACHE = "offline-v1";
const SHELL = new Set(["/", "/map.js"]);
const SCRIPTS = new Set(["/map.js"]);   // stored under the whole URL (the page asks for /map.js?v=BUILD)
const revalidating = new Map();   // shell key -> the live fetch in progress
const KEEP = new Set(["/", "/manifest.webmanifest", "/icon-192.png", "/icon-512.png", "/icon-maskable-512.png", "/api/apps", "/api/repos"]);
// One entry fetched and stored; an answer that is not 2xx is an error, never stored.
async function keep(cache, key, url = key) {
  const res = await fetch(url, { cache: "no-cache" });
  if (!res.ok) throw new Error(url + ": HTTP " + res.status);
  await cache.put(key, res);
}
// Each entry stands alone: a failed one is logged and the rest are stored.
async function keepEach(jobs) {
  for (const r of await Promise.allSettled(jobs)) if (r.status === "rejected") console.error("not stored:", r.reason);
}
// Preview images, one per tile (the ?v= version is not part of the key): a missing or newer one is fetched.
async function keepPreviews(cache) {
  const list = await cache.match("/api/apps");
  if (!list) { console.error("no stored tile list, so no previews"); return; }
  const apps = await list.json();
  await keepEach(apps.filter((a) => a.img).map(async (a) => {
    const want = new URL(a.img, self.location.origin), had = await cache.match(want.pathname);
    if (had && new URL(had.url).search === want.search) return;
    await keep(cache, want.pathname, want.href);
  }));
}
const FILES_CACHE = "files-v1";   // the page reads it too, to say which file tiles open without the PC
const UNSAVED = "Not saved on this phone yet: open it once while connected.";
const NOT_KEPT = "This file is not kept on the phone.";
// The live answer for an own file, asked with the stored copy's ETag (304: unchanged). It is stored when the server marks it
// for offline use, and the stored copy is dropped when a new answer is not so marked.
async function askFile(files, path, kept) {
  const res = await fetch(path, { cache: "no-store", headers: kept ? { "If-None-Match": kept.headers.get("ETag") } : {} });
  if (res.status === 200 && res.headers.has("X-Offline-File")) await files.put(path, res.clone());
  else if (res.status === 200) await files.delete(path);
  return res;
}
// The stored own files made to match the stored list.
async function syncFiles(cache) {
  const list = await cache.match("/api/apps");
  if (!list) { console.error("no stored tile list, so no own files"); return; }
  const apps = await list.json(), files = await caches.open(FILES_CACHE);
  const own = apps.filter((a) => a.file && a.offline);
  // an unreadable apps.json names no entries at all: nothing is dropped for that
  if (!apps.some((a) => a.slug === "apps-json" && a.error)) {
    const named = new Set(own.map((a) => a.url));
    for (const q of await files.keys()) if (!named.has(new URL(q.url).pathname)) await files.delete(q);
  }
  await keepEach(own.filter((a) => !a.error).map(async (a) => {
    const res = await askFile(files, a.url, await files.match(a.url));
    if (!res.ok && res.status !== 304) throw new Error(a.url + ": HTTP " + res.status);
  }));
}
// What the tile list brings with it. One run after another, so two page loads at once fetch a file only once.
let refreshing = Promise.resolve();
function keepListed(cache) {
  const run = () => keepEach([keepPreviews(cache), syncFiles(cache)]);
  return (refreshing = refreshing.then(run, run));
}
// Why there is no copy to show: the stored list knows a file that is not kept; of any other it is only known not to be saved.
async function noCopy(path) {
  const list = await (await caches.open(KEEP_CACHE)).match("/api/apps");
  const tile = list && (await list.json()).find((a) => a.file && a.url === path);
  return tile && !tile.offline ? NOT_KEPT : UNSAVED;
}
// A request for an own file: the live answer, or the stored copy when the PC can't be reached (as for "the rest" below).
async function ownFile(path) {
  const files = await caches.open(FILES_CACHE), kept = await files.match(path);
  const live = askFile(files, path, kept);
  live.catch(() => {});   // the PC being unreachable, answered below
  try {
    const res = await (kept ? Promise.race([live, new Promise((ok) => setTimeout(() => ok(null), 4000))]) : live);
    if (res && res.status < 500 && res.status !== 304 && !(res.status === 410 && kept)) return res;
  } catch (err) { /* no connection: the stored copy below */ }
  return (await files.match(path)) || new Response('<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><p>' + (await noCopy(path)) + "</p>",
    { status: 503, headers: { "Content-Type": "text/html; charset=utf-8" } });
}
// The fonts the page draws Latin text with (the two Latin subsets of each family), so a page opened with the PC hung is not held up by them.
async function fontsOf(cache) {
  const page = await (await cache.match("/")).text();
  return [...new Set(page.match(/\/fonts\/[a-z0-9-]+-latin(?:-ext)?\.woff2/g) || [])].map((f) => keep(cache, f));
}
// The page's script URLs (with their ?v=BUILD) as the stored page names them.
async function scriptsOf(cache) {
  const page = await (await cache.match("/")).text();
  return [...page.matchAll(/<script src="(\/map\.js(?:\?v=[^"]*)?)"/g)].map((m) => m[1]);
}
// A script version stored; the stored copies of its other versions are dropped.
async function keepScript(cache, key) {
  await keep(cache, key);
  const path = key.split("?")[0];
  for (const q of await cache.keys()) { const u = new URL(q.url); if (u.pathname === path && u.pathname + u.search !== key) await cache.delete(q); }
}
self.addEventListener("install", (e) => e.waitUntil((async () => {
  const cache = await caches.open(KEEP_CACHE);
  await keep(cache, "/");   // without the page there is no stored copy: only this entry fails the install
  await keepEach(await fontsOf(cache));
  await keepEach((await scriptsOf(cache)).map((k) => keepScript(cache, k)));
  await keepEach([...KEEP].filter((k) => k !== "/").map((k) => keep(cache, k)));
  await keepListed(cache);
  await self.skipWaiting();
})()));
// A shell file: the stored copy now, the live copy stored behind it. No stored copy: the live answer (an error stays an error).
async function shell(e, r, key, store) {
  const cache = await store;
  const kept = await cache.match(key);
  if (kept && r.mode === "navigate" && revalidating.size) {   // a page request during any shell refetch: wait for all of them (3 s at most), so the page and its script are of one build
    await Promise.race([Promise.allSettled([...revalidating.values()]), new Promise((ok) => setTimeout(ok, 3000))]);
    return (await cache.match(key)) || kept;
  }
  const running = revalidating.get(key);
  const fresh = running || fetch(r.mode === "navigate" ? key : r, { cache: "no-cache" }).then(async (res) => {
    if (res.ok) await store_(cache, key, res.clone());
    return res;
  });
  if (!running) {
    revalidating.set(key, fresh);
    const done = fresh.then(async (res) => {
      // As before, a page load refreshes the Apps list and its previews, whichever tab it opens on.
      if (res.ok && key === "/") { await keepEach([keep(cache, "/api/apps")]); await keepListed(cache); }
    }, () => {}).finally(() => revalidating.delete(key));   // a failed fetch is the PC being unreachable, answered below
    e.waitUntil(done);
  }
  return kept || fresh.then((res) => res.clone());
}
// A shell entry stored; for a script, its other versions are dropped.
async function store_(cache, key, res) {
  await cache.put(key, res);
  const path = key.split("?")[0];
  if (SCRIPTS.has(path)) for (const q of await cache.keys()) { const u = new URL(q.url); if (u.pathname === path && u.pathname + u.search !== key) await cache.delete(q); }
}
// The page asks (before a reload for a new build): fetch the page and its scripts now, answer when stored.
self.addEventListener("message", (e) => {
  if (e.data && e.data.type === "no-first-status") return void early.delete(e.source.id);   // opened hidden: it asks when shown
  if (!e.data || e.data.type !== "refresh" || !e.ports[0]) return;
  e.waitUntil((async () => {
    try {
      const cache = await caches.open(KEEP_CACHE);
      await Promise.allSettled([...revalidating.values()]);
      await keep(cache, "/");
      await keepEach((await scriptsOf(cache)).map((k) => keepScript(cache, k)));
      await keepEach(await fontsOf(cache));
    } catch (err) { console.error("refresh failed", err); }
    e.ports[0].postMessage("done");
  })());
});
// The first status answer travels while the page is read: the navigation asks for what the page's first script will ask for
// (FIRST_STATUS, web/index.html) and the answer is handed to that one request, so it is as new as this opening of the page and no
// other. It is never stored. A failed one fails the page's request, and the page then asks itself.
const FIRST_STATUS = "/api/status?slim=1";
const early = new Map();   // client id of the page being opened -> its first status answer, on the way
// Asked as not from a viewer: the page may open hidden and never ask. A shown page polls again at once after this slim answer,
// and that poll counts it. X-Early-Status tells this request from a tool's: a page is opening, so the server reads at once and
// builds the status once more from that reading.
async function firstStatus() {
  const res = await fetch(FIRST_STATUS, { cache: "no-store", signal: AbortSignal.timeout(15000), headers: { "X-Not-A-Viewer": "1", "X-Early-Status": "1" } });
  if (!res.ok) throw new Error(FIRST_STATUS + ": HTTP " + res.status);
  return new Response(await res.arrayBuffer(), res);   // the whole body first: a cut one fails here, not in the page
}
function askEarly(e) {
  const id = e.resultingClientId;
  if (!id) { console.warn("no client id at navigation: the page asks for its first status itself"); return; }
  const answer = firstStatus();
  early.set(id, answer);
  e.waitUntil(answer.then(() => {}, (err) => console.error("first status not fetched ahead", err)));
  setTimeout(() => early.delete(id), 15000);   // a page that never asks (closed, framed): the answer is dropped
}
self.addEventListener("fetch", (e) => {
  const r = e.request, u = new URL(r.url);
  const key = u.pathname === "/index.html" ? "/" : SCRIPTS.has(u.pathname) ? u.pathname + u.search : u.pathname;
  if (r.method === "GET" && u.origin === self.location.origin) {
    if (r.mode === "navigate" && key === "/") askEarly(e);
    else if (u.pathname + u.search === FIRST_STATUS && early.has(e.clientId)) {
      const answer = early.get(e.clientId);
      early.delete(e.clientId);
      return e.respondWith(answer);
    }
  }
  if (r.method === "GET" && u.origin === self.location.origin && key.startsWith("/app-file/")) return e.respondWith(ownFile(key));
  if (r.method === "GET" && u.origin === self.location.origin && key.startsWith("/fonts/")) {   // fonts never change under their name: stored once, then from the store
    return e.respondWith(caches.open(KEEP_CACHE).then(async (cache) => {
      const kept = await cache.match(key);
      if (kept) return kept;
      const res = await fetch(r);
      if (res.ok) await cache.put(key, res.clone());
      return res;
    }));
  }
  if (r.method !== "GET" || u.origin !== self.location.origin || !(KEEP.has(key) || SHELL.has(u.pathname === "/index.html" ? "/" : u.pathname) || key.startsWith("/api/app-preview/"))) return;
  const store = caches.open(KEEP_CACHE);
  if (SHELL.has(u.pathname === "/index.html" ? "/" : u.pathname)) return e.respondWith(shell(e, r, key, store));
  const live = store.then(async (cache) => {
    const res = await fetch(r);
    if (res.ok) await cache.put(key, res.clone());
    return res;
  });
  // After a live answer: a new tile list brings its images, and a page load refreshes the list, whichever tab it opens on.
  // (A failed fetch is the PC being unreachable, answered below; a failed refresh is logged by the browser.)
  if (key === "/" || key === "/api/apps") e.waitUntil(live.then(async (res) => {
    if (!res.ok) return;
    const cache = await store;
    if (key === "/") await keepEach([keep(cache, "/api/apps")]);
    await keepListed(cache);
  }, () => {}));
  e.respondWith((async () => {
    const kept = await (await store).match(key);
    if (!kept) return live;
    live.catch(() => {});   // answered from the kept copy: a late failure is expected
    const slow = new Promise((ok) => setTimeout(() => ok(null), 4000));
    try {
      const res = await Promise.race([live, slow]);
      if (res && res.status < 500) return res;
    } catch (err) { /* no connection: the stored copy below */ }
    const copy = (await (await store).match(key)) || kept;   // a live answer may have been stored while this one waited
    const headers = new Headers(copy.headers);
    headers.set("X-Stored-Copy", "1");
    return new Response(copy.body, { status: copy.status, headers });
  })());
});
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));
