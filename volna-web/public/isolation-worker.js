// GitHub Pages cannot set isolation headers. The build embeds the release manifest.
const scope = self.registration.scope;
const prefix = `volna:${scope}:`;
const cacheName = prefix + release.version;
const urls = new Set(release.paths.map(path => new URL(path, scope).href));
urls.add(scope);
const binaries = new Set(Object.values(release.assets).map(asset => new URL(asset.path, scope).href));
let preload;

self.addEventListener('install', event => event.waitUntil(self.skipWaiting()));
self.addEventListener('activate', event => event.waitUntil(self.clients.claim()));

// Start the large transfer before the isolation reload. The next page consumes
// the same stream, even when HTTP caching is disabled.
self.addEventListener('message', event => {
  const url = event.data?.preload;
  if (!binaries.has(url) || preload) return;
  const response = load(new Request(url), event).catch(() => null);
  preload = { url, response };
  event.waitUntil(response.then(() => {}));
});

async function load(request, event) {
  const cache = await caches.open(cacheName).catch(() => null);
  const cached = await cache?.match(request).catch(() => null);
  if (cached) return cached;
  const response = await fetch(request, { cache: 'no-cache' });
  if (cache && response.status === 200) {
    event.waitUntil(cache.put(request, response.clone()).catch(() => {}));
  }
  return response;
}

async function serve(event) {
  const { request } = event;
  let response;
  if (preload?.url === request.url && !request.headers.has('Range')) {
    const pending = preload.response;
    preload = undefined;
    response = await pending;
  }
  const cacheable = urls.has(request.url) && !request.headers.has('Range');
  response ??= await (cacheable ? load(request, event) : fetch(request));
  const headers = new Headers(response.headers);
  headers.set('Cross-Origin-Opener-Policy', 'same-origin');
  headers.set('Cross-Origin-Embedder-Policy', 'require-corp');
  return new Response(response.body, {
    status: response.status, statusText: response.statusText, headers,
  });
}

self.addEventListener('fetch', event => {
  const request = event.request;
  if (request.method !== 'GET' || !request.url.startsWith(scope)
      || (request.cache === 'only-if-cached' && request.mode !== 'same-origin')) return;
  event.respondWith(serve(event));
});

self.addEventListener('message', event => {
  if (event.data !== 'viewer-ready') return;
  event.waitUntil(caches.keys().then(keys => Promise.all(keys
    .filter(key => key.startsWith(prefix) && key !== cacheName)
    .map(key => caches.delete(key)))));
});
