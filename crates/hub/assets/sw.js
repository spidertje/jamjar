// jamjar offline shell: always try the network first (a jam is live or
// it is nothing), but a plane, a tunnel or a flaky wifi should still give
// you the room back instead of a browser error page.
const CACHE = 'jamjar-shell';
const SHELL = ['/jam', '/jam.js', '/jamjam.js', '/jamjam_bg.wasm', '/qr.js', '/icon.svg', '/manifest.webmanifest'];

self.addEventListener('install', (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (e) => {
  e.waitUntil(
    caches
      .keys()
      .then((ks) => Promise.all(ks.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener('fetch', (e) => {
  const u = new URL(e.request.url);
  if (e.request.method !== 'GET' || u.origin !== location.origin) return; // API/WS ride the network alone
  if (u.pathname === '/' || u.pathname === '/join' || SHELL.includes(u.pathname)) {
    e.respondWith(
      fetch(e.request)
        .then((r) => {
          const copy = r.clone();
          caches.open(CACHE).then((c) => c.put(e.request, copy));
          return r;
        })
        .catch(() => caches.match(e.request)),
    );
  }
});
