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
  const code = readFileSync(new URL('../../static/sw.js', import.meta.url), 'utf8');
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

describe('shared text', () => {
  const { sharedText } = loadPageHelpers();

  it('joins title, text and url in that order, one per line', () => {
    assert.equal(sharedText({ title: 'Notes', text: 'Buy milk', url: 'https://example.com/a' }), 'Notes\nBuy milk\nhttps://example.com/a');
  });

  it('drops a part an earlier one already holds, as when Android puts the link in text', () => {
    assert.equal(sharedText({ title: 'Example', text: 'Look: https://example.com/a', url: 'https://example.com/a' }), 'Example\nLook: https://example.com/a');
    assert.equal(sharedText({ title: 'https://example.com/a', text: 'https://example.com/a', url: '' }), 'https://example.com/a');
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

  it('hands the page every file with its name, type and bytes, then forgets them', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    const form = shareForm({
      files: [
        new File(['first photo'], 'IMG_0001.jpg', { type: 'image/jpeg' }),
        new File(['второй'], 'заметка.txt', { type: 'text/plain' }),
      ],
      title: 'ignored when files come along',
    });

    const response = await receiveShare(sharePost(form));
    assert.equal(response.status, 303);
    assert.equal(locationOf(response), '/?shared=1');

    const share = await takeShare(storage);
    assert.deepEqual(share.files.map((file) => [file.name, file.type]), [
      ['IMG_0001.jpg', 'image/jpeg'],
      ['заметка.txt', 'text/plain'],
    ]);
    assert.deepEqual(await Promise.all(share.files.map((file) => file.text())), ['first photo', 'второй']);
    assert.ok(share.files.every((file) => file instanceof File));

    assert.equal(storage.caches.size, 0, 'the share is deleted once taken');
    assert.equal(await takeShare(storage), null, 'and fills the form only once');
  });

  it('hands the page shared text with no files', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    await receiveShare(sharePost(shareForm({ title: 'Example', text: 'https://example.com/a', url: '' })));
    const share = await takeShare(storage);
    assert.deepEqual(share, { files: [], text: 'Example\nhttps://example.com/a' });
  });

  it('replaces an earlier share nobody opened', async () => {
    const storage = new FakeCacheStorage();
    const { receiveShare } = loadWorker(storage);
    await receiveShare(sharePost(shareForm({ files: [new File(['1'], 'one.txt'), new File(['2'], 'two.txt')] })));
    await receiveShare(sharePost(shareForm({ files: [new File(['3'], 'three.txt')] })));
    const share = await takeShare(storage);
    assert.deepEqual(share.files.map((file) => file.name), ['three.txt']);
  });

  it('sends the page a failure, and keeps nothing, when storage runs out', async () => {
    const storage = new FakeCacheStorage({ failPut: (key) => key === '/share-target/file/1' });
    const { receiveShare } = loadWorker(storage);
    const form = shareForm({ files: [new File(['small'], 'a.txt'), new File(['too big'], 'b.mp4')] });

    const response = await receiveShare(sharePost(form));
    assert.equal(response.status, 303);
    assert.equal(locationOf(response), '/?shared=failed');
    assert.equal(storage.caches.size, 0, 'the part that fit is dropped');
    assert.equal(await takeShare(storage), null);
  });

  it('gives null when nothing was shared', async () => {
    assert.equal(await takeShare(new FakeCacheStorage()), null);
  });
});
