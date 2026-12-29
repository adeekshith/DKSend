import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// Cache Storage as sw.js and app.js use it: named caches of key -> Response
class FakeCacheStorage {
  constructor({ failPut = () => false } = {}) {
    this.caches = new Map();
    this.failPut = failPut;
  }
  async open(name) {
    if (!this.caches.has(name)) {
      this.caches.set(name, new FakeCache(this.failPut));
    }
    return this.caches.get(name);
  }
  async delete(name) {
    return this.caches.delete(name);
  }
  async has(name) {
    return this.caches.has(name);
  }
  async keys() {
    return [...this.caches.keys()];
  }
}

class FakeCache {
  constructor(failPut) {
    this.entries = new Map();
    this.failPut = failPut;
  }
  async put(key, response) {
    if (this.failPut(key)) {
      throw new DOMException('The quota has been exceeded.', 'QuotaExceededError');
    }
    this.entries.set(key, await response.blob());
  }
  async match(key) {
    return this.entries.has(key) ? new Response(this.entries.get(key)) : undefined;
  }
}

// Node resolves no relative URL; a worker resolves against its own
class WorkerResponse extends Response {
  static redirect(url, status) {
    return Response.redirect(new URL(url, 'http://localhost/'), status);
  }
}

function loadWorker(cacheStorage) {
  const listeners = {};
  const calls = { skipWaiting: 0, claim: 0 };
  const self = {
    addEventListener: (type, handler) => {
      listeners[type] = handler;
    },
    skipWaiting: () => {
      calls.skipWaiting += 1;
    },
    clients: {
      claim: async () => {
        calls.claim += 1;
      },
    },
  };
  const code = readFileSync(new URL('../../src/sw.js', import.meta.url), 'utf8');
  const run = new Function('self', 'caches', 'Response', `${code}\nreturn { shareRecord, receiveShare };`);
  return { ...run(self, cacheStorage, WorkerResponse), listeners, calls };
}

// app.js's top-level helpers, on a page without the upload form
function loadPageHelpers() {
  const document = {
    getElementById: () => null,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener() {},
  };
  const code = readFileSync(new URL('../../static/app.js', import.meta.url), 'utf8');
  const run = new Function('document', 'navigator', 'window', `${code}\nreturn { takeShare, sharedText };`);
  return run(document, {}, {});
}

const shareForm = ({ files = [], title, text, url } = {}) => {
  const form = new FormData();
  for (const file of files) {
    form.append('files', file);
  }
  for (const [name, value] of Object.entries({ title, text, url })) {
    if (value !== undefined) {
      form.append(name, value);
    }
  }
  return form;
};

const sharePost = (form, path = '/share') =>
  new Request(`http://localhost${path}`, { method: 'POST', body: form });

const locationOf = (response) => {
  const url = new URL(response.headers.get('location'));
  return url.pathname + url.search;
};

// The id a stored share's page is sent to take it by
const shareIdOf = (response) => new URL(response.headers.get('location')).searchParams.get('shared');

describe('shared text', () => {
  const { sharedText } = loadPageHelpers();

  it('joins title, text and url in that order, one per line', () => {
    assert.equal(sharedText({ title: 'Notes', text: 'Buy milk', url: 'https://example.com/a' }), 'Notes\nBuy milk\nhttps://example.com/a');
  });

  it('drops a link the text already holds, as when Android repeats it there', () => {
    assert.equal(sharedText({ title: 'Example', text: 'Look: https://example.com/a', url: 'https://example.com/a' }), 'Example\nLook: https://example.com/a');
    assert.equal(sharedText({ title: 'https://example.com/a', text: '', url: 'https://example.com/a' }), 'https://example.com/a');
  });

  it('drops an exact repeat', () => {
    assert.equal(sharedText({ title: 'Meeting at 3', text: 'Meeting at 3', url: '' }), 'Meeting at 3');
  });

  it('keeps a part that only appears inside an earlier one', () => {
    assert.equal(sharedText({ title: 'Release notes for v2', text: 'v2', url: '' }), 'Release notes for v2\nv2');
  });

  it('skips empty and missing parts and trims each', () => {
    assert.equal(sharedText({ title: '  ', text: '\n hello \n', url: undefined }), 'hello');
    assert.equal(sharedText({}), '');
  });
});

describe('share target worker', () => {
  it('keeps only real files from the form, and its text fields', () => {
    const { shareRecord } = loadWorker(new FakeCacheStorage());
    const form = shareForm({ files: [new File(['a'], 'a.jpg', { type: 'image/jpeg' }), new File([], '')], title: 'T' });
    const { files, index } = shareRecord(form);
    assert.deepEqual(files.map((file) => file.name), ['a.jpg']);
    assert.deepEqual(index, {
      title: 'T',
      text: '',
      url: '',
      files: [{ key: '/share-target/file/0', name: 'a.jpg', type: 'image/jpeg' }],
    });
  });

  // Names as Chromium's formData() hands them over; Node's parser would
  // already have decoded them
  it('restores the quote and line breaks Chromium escapes in a file name', () => {
    const { shareRecord } = loadWorker(new FakeCacheStorage());
    const names = ['say %22hi%22.txt', 'two%0D%0Alines.txt', '100%25.txt'];
    const { index } = shareRecord(shareForm({ files: names.map((name) => new File(['hi'], name)) }));
    assert.deepEqual(index.files.map((file) => file.name), ['say "hi".txt', 'two\r\nlines.txt', '100%25.txt']);
  });

  it('answers only a POST to /share', async () => {
    const { listeners } = loadWorker(new FakeCacheStorage());
    const answered = (request) => {
      let response = null;
      listeners.fetch({ request, respondWith: (promise) => { response = promise; } });
      return response;
    };
    assert.equal(answered(new Request('http://localhost/')), null);
    assert.equal(answered(new Request('http://localhost/share')), null);
    assert.equal(answered(sharePost(shareForm({ text: 'x' }), '/')), null);
    assert.equal(answered(new Request('http://localhost/static/app.js')), null);
    const response = await answered(sharePost(shareForm({ text: 'x' })));
    assert.equal(response.status, 303);
  });

  it('takes control at once instead of after every tab closes', async () => {
    const { listeners, calls } = loadWorker(new FakeCacheStorage());
    listeners.install({});
    assert.equal(calls.skipWaiting, 1);
    const pending = [];
    listeners.activate({ waitUntil: (promise) => pending.push(promise) });
    await Promise.all(pending);
    assert.equal(calls.claim, 1);
  });
});

describe('a share from the worker to the page', () => {
  const { takeShare } = loadPageHelpers();
  const HOUR = 60 * 60 * 1000;

  it('hands its page every file with its name, type and bytes, then forgets them', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    const form = shareForm({
      files: [
        new File(['first photo'], 'IMG_0001.jpg', { type: 'image/jpeg' }),
        new File(['второй'], 'заметка.txt', { type: 'text/plain' }),
      ],
    });

    const response = await receiveShare(sharePost(form));
    assert.equal(response.status, 303);
    const id = shareIdOf(response);
    assert.match(id, /^\d+-[0-9a-f]{8}$/);

    const share = await takeShare(storage, id);
    assert.deepEqual(share.files.map((file) => [file.name, file.type]), [
      ['IMG_0001.jpg', 'image/jpeg'],
      ['заметка.txt', 'text/plain'],
    ]);
    assert.deepEqual(await Promise.all(share.files.map((file) => file.text())), ['first photo', 'второй']);
    assert.ok(share.files.every((file) => file instanceof File));

    assert.equal(storage.caches.size, 0, 'the share is deleted once taken');
    assert.equal(await takeShare(storage, id), null, 'and fills the form only once');
  });

  it('hands its page shared text with no files', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    const response = await receiveShare(sharePost(shareForm({ title: 'Example', text: 'https://example.com/a', url: '' })));
    const share = await takeShare(storage, shareIdOf(response));
    assert.deepEqual(share, { files: [], text: 'Example\nhttps://example.com/a' });
  });

  it('hands files and their text over together, for the page to say the text is left out', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    const form = shareForm({ files: [new File(['x'], 'shot.png', { type: 'image/png' })], text: 'https://example.com/a' });
    const share = await takeShare(storage, shareIdOf(await receiveShare(sharePost(form))));
    assert.deepEqual(share.files.map((file) => file.name), ['shot.png']);
    assert.equal(share.text, 'https://example.com/a');
  });

  it('keeps two shares made at once apart, each for its own page', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    const [first, second] = await Promise.all([
      receiveShare(sharePost(shareForm({ files: [new File(['1'], 'one.txt')] }))),
      receiveShare(sharePost(shareForm({ files: [new File(['2'], 'two.txt')] }))),
    ]);
    assert.notEqual(shareIdOf(first), shareIdOf(second));
    // The second page may well load first
    const names = async (response) => (await takeShare(storage, shareIdOf(response))).files.map((file) => file.name);
    assert.deepEqual(await names(second), ['two.txt']);
    assert.deepEqual(await names(first), ['one.txt']);
  });

  it("drops shares nobody opened within an hour, and the first version's single cache", async () => {
    const storage = new FakeCacheStorage();
    const now = Date.now();
    const stale = `dksend-share-${now - 2 * HOUR}-0000aaaa`;
    const recent = `dksend-share-${now - 60 * 1000}-0000bbbb`;
    for (const name of [stale, recent, 'dksend-share', 'unrelated-cache']) {
      await storage.open(name);
    }
    const { receiveShare } = loadWorker(storage);
    const response = await receiveShare(sharePost(shareForm({ text: 'new' })));
    const names = await storage.keys();
    assert.ok(!names.includes(stale) && !names.includes('dksend-share'), names.join());
    assert.ok(names.includes(recent) && names.includes('unrelated-cache'), names.join());
    assert.ok(names.includes(`dksend-share-${shareIdOf(response)}`));
  });

  it('sends the page a failure, and keeps nothing of that share, when storage runs out', async () => {
    const storage = new FakeCacheStorage({ failPut: (key) => key === '/share-target/file/1' });
    const { receiveShare } = loadWorker(storage);
    const form = shareForm({ files: [new File(['small'], 'a.txt'), new File(['too big'], 'b.mp4')] });

    const response = await receiveShare(sharePost(form));
    assert.equal(response.status, 303);
    assert.equal(locationOf(response), '/?shared=failed');
    assert.equal(storage.caches.size, 0, 'the part that fit is dropped');
  });

  it('gives null, and makes no cache, for an id with nothing stored', async () => {
    const storage = new FakeCacheStorage();
    assert.equal(await takeShare(storage, 'failed'), null);
    assert.equal(await takeShare(storage, '1767000000000-deadbeef'), null);
    assert.equal(storage.caches.size, 0);
  });
});
