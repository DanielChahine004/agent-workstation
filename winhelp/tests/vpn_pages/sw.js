// a service worker that does nothing: registering it is the point (spec_vpn_fix5.md, item 3)
self.addEventListener('install', () => self.skipWaiting());
