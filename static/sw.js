// Installed-app support. The manifest's share_target turns a pick from the
// system Share menu into a POST to /share; this worker keeps what it carries
// in Cache Storage and sends the browser on to the upload page, which fills
// the form with it (app.js). Every other request goes to the network
// untouched: there is no offline cache.

// app.js reads the share back under these two names
const SHARE_CACHE = 'dksend-share';
const SHARE_INDEX = '/share-target/index';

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
      files: files.map((file, i) => ({ key: `/share-target/file/${i}`, name: file.name, type: file.type })),
    },
  };
};

const storeShare = async (form) => {
  const { files, index } = shareRecord(form);
  await caches.delete(SHARE_CACHE);
  const cache = await caches.open(SHARE_CACHE);
  for (const [i, file] of files.entries()) {
    await cache.put(index.files[i].key, new Response(file));
  }
  // Last, so the page never finds an index whose files are missing
  await cache.put(SHARE_INDEX, new Response(JSON.stringify(index)));
};

const receiveShare = async (request) => {
  try {
    await storeShare(await request.formData());
    return Response.redirect('/?shared=1', 303);
  } catch (_) {
    // Typically a QuotaExceededError: the share is bigger than the storage
    // the browser grants this site. Drop what fit; the page explains.
    await caches.delete(SHARE_CACHE).catch(() => {});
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
