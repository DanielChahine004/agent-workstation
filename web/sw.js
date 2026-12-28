// Service worker of the Workstation dashboard core: the offline copy. (Web Push is the push app, apps/push/sw.js, registered at its own scope.)
// Offline copy: the page, its scripts, icons, the Apps tab's lists and their preview images are stored when the worker is
// installed (so one visit is enough). The fonts are not: stored then, they would be downloaded beside the first screen; the
// page asks for them once the Map is visible.
// Shell (SHELL: the page and its script): stale-while-revalidate. The stored copy is answered at once, so a slow link
// costs no round trip at start; a live fetch (If-None-Match, so a 304 when nothing changed) follows and replaces the stored
// copy. A new build is therefore stored after the visit that finds it, and the page's own build check (web_ver in the status
// answer) reloads once; a page request that finds that fetch still running waits for it (up to 3 s), so the reload gets the
// new build.
// Fonts (/fonts/): stored on first use, and the Latin ones when the page says the Map is visible ("fonts" message), then
// answered from the store (the name changes if the file does). The server marks them immutable, so one the page already has
// comes from the browser's cache, not the network.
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
// A font from the store, else fetched and stored; the page's request and keepFonts share one fetch of a file.
const fetchingFonts = new Map();
async function font(cache, key, request = key) {
  const kept = await cache.match(key);
  if (kept) return kept;
  let got = fetchingFonts.get(key);
  if (!got) {
    got = fetch(request).then(async (res) => { if (res.ok) await cache.put(key, res.clone()); return res; }).finally(() => fetchingFonts.delete(key));
    fetchingFonts.set(key, got);
  }
  return (await got).clone();
}
// The fonts the page draws Latin text with (the two Latin subsets of each family), so a page opened with the PC hung is not held up by them.
async function keepFonts(cache) {
  const page = await (await cache.match("/")).text();
  await keepEach([...new Set(page.match(/\/fonts\/[a-z0-9-]+-latin(?:-ext)?\.woff2/g) || [])].map(async (f) => {
    const res = await font(cache, f);
    if (!res.ok) throw new Error(f + ": HTTP " + res.status);
  }));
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
  await keepEach((await scriptsOf(cache)).map((k) => keepScript(cache, k)));
  await keepEach([...KEEP].filter((k) => k !== "/").map((k) => keep(cache, k)));
  await keepPreviews(cache);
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
      if (res.ok && key === "/") { await keepEach([keep(cache, "/api/apps")]); await keepPreviews(cache); }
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
// The page says the Map is visible ("fonts"), or asks (before a reload for a new build) to fetch the page and its scripts
// now and answer when stored ("refresh").
self.addEventListener("message", (e) => {
  if (e.data && e.data.type === "fonts") return e.waitUntil(caches.open(KEEP_CACHE).then(keepFonts));
  if (!e.data || e.data.type !== "refresh" || !e.ports[0]) return;
  e.waitUntil((async () => {
    try {
      const cache = await caches.open(KEEP_CACHE);
      await Promise.allSettled([...revalidating.values()]);
      await keep(cache, "/");
      await keepEach((await scriptsOf(cache)).map((k) => keepScript(cache, k)));
      await keepFonts(cache);
    } catch (err) { console.error("refresh failed", err); }
    e.ports[0].postMessage("done");
  })());
});
self.addEventListener("fetch", (e) => {
  const r = e.request, u = new URL(r.url);
  const key = u.pathname === "/index.html" ? "/" : SCRIPTS.has(u.pathname) ? u.pathname + u.search : u.pathname;
  if (r.method === "GET" && u.origin === self.location.origin && key.startsWith("/fonts/")) {   // fonts never change under their name: stored once, then from the store
    return e.respondWith(caches.open(KEEP_CACHE).then((cache) => font(cache, key, r)));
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
    await keepPreviews(cache);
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
