// Installed-app support. The manifest's share_target turns a pick from the
// system Share menu into a POST to /share; this worker keeps what it carries
// in Cache Storage and sends the browser on to the upload page, which fills
// the form with it (app.js). Every other request goes to the network
// untouched: there is no offline cache.

// Each share gets its own cache, named by an id the page receives as
// ?shared=<id>, so two shares at once can't take each other's place. app.js
// reads them under the same names.
const SHARE_CACHE_PREFIX = 'dksend-share-';
const SHARE_INDEX = '/share-target/index';
// A share whose page never opened is dropped once it is this old
const ABANDONED_AFTER_MS = 60 * 60 * 1000;

// Starts with the time it was made, for pruning
const newShareId = () => `${Date.now()}-${crypto.randomUUID().slice(0, 8)}`;

// Also catches 'dksend-share', the single cache of the first version
const isAbandoned = (cacheName, now) =>
  cacheName.startsWith('dksend-share') &&
  !(now - Number(cacheName.slice(SHARE_CACHE_PREFIX.length).split('-')[0]) < ABANDONED_AFTER_MS);

const pruneAbandonedShares = async (now) => {
  for (const name of await caches.keys()) {
    if (isAbandoned(name, now)) {
      await caches.delete(name);
    }
  }
};

// The HTML multipart encoding escapes exactly these three in a file name, so
// a name that really holds "%22" can't be told apart and comes back as a quote
const NAME_ESCAPES = { '%22': '"', '%0D': '\r', '%0A': '\n' };
const unescapedName = (name) => name.replace(/%(22|0D|0A)/gi, (escape) => NAME_ESCAPES[escape.toUpperCase()]);

// Each file is stored under its own key; the index lists them along with the
// text parts. A form's empty file input still sends a nameless, empty part.
const shareRecord = (form) => {
  const files = form
    .getAll('files')
    .filter((value) => typeof value !== 'string' && (value.name || value.size));
  const field = (name) => {
    const value = form.get(name);
    return typeof value === 'string' ? value : '';
  };
  return {
    files,
    index: {
      title: field('title'),
      text: field('text'),
      url: field('url'),
      files: files.map((file, i) => ({ key: `/share-target/file/${i}`, name: unescapedName(file.name), type: file.type })),
    },
  };
};

const storeShare = async (form, id) => {
  const { files, index } = shareRecord(form);
  const cache = await caches.open(SHARE_CACHE_PREFIX + id);
  for (const [i, file] of files.entries()) {
    await cache.put(index.files[i].key, new Response(file));
  }
  // Last, so the page never finds an index whose files are missing
  await cache.put(SHARE_INDEX, new Response(JSON.stringify(index)));
};

const receiveShare = async (request) => {
  const id = newShareId();
  try {
    await pruneAbandonedShares(Date.now());
    await storeShare(await request.formData(), id);
    return Response.redirect(`/?shared=${id}`, 303);
  } catch (_) {
    // Typically a QuotaExceededError: the share is bigger than the storage
    // the browser grants this site. Drop what fit; the page explains.
    await caches.delete(SHARE_CACHE_PREFIX + id).catch(() => {});
    return Response.redirect('/?shared=failed', 303);
  }
};

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));

self.addEventListener('fetch', (event) => {
  const { request } = event;
  if (request.method === 'POST' && new URL(request.url).pathname === '/share') {
    event.respondWith(receiveShare(request));
  }
});
