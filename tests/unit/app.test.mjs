import { describe, it, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// Minimal DOM mock for testing app.js event wiring
class MockElement {
  constructor(tag, attrs = {}) {
    this.tagName = tag;
    this.id = attrs.id || '';
    this.type = attrs.type || '';
    this.required = attrs.required || false;
    this.classList = new MockClassList();
    this.children = [];
    this._listeners = {};
    this.textContent = '';
    this.innerHTML = '';
    this.value = '';
    this.dataset = {};
    this.files = [];
    this.style = {};
    this.attributes = {};
  }
  getAttribute(name) {
    return name in this.attributes ? this.attributes[name] : null;
  }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }
  addEventListener(event, handler) {
    if (!this._listeners[event]) this._listeners[event] = [];
    this._listeners[event].push(handler);
  }
  dispatchEvent(event) {
    const handlers = this._listeners[event.type] || [];
    for (const h of handlers) h(event);
  }
  querySelector(sel) {
    if (sel === 'span') return this.children.find((c) => c.tagName === 'span') || null;
    if (sel === '[data-result]') return null;
    if (sel === 'button[type="submit"]') {
      return this.children.find((c) => c.tagName === 'button' && c.type === 'submit') || null;
    }
    return null;
  }
  getElementById(id) {
    if (this.id === id) return this;
    for (const child of this.children) {
      const found = child.getElementById?.(id);
      if (found) return found;
    }
    return null;
  }
  closest() {
    return null;
  }
  remove() {}
  focus() {}
  select() {}
  reset() {
    this.value = '';
    this.files = [];
  }
  createElement(tag) {
    return new MockElement(tag);
  }
  appendChild(child) {
    this.children.push(child);
  }
}

class MockClassList {
  constructor() {
    this._classes = new Set();
  }
  add(cls) {
    this._classes.add(cls);
  }
  remove(cls) {
    this._classes.delete(cls);
  }
  toggle(cls, force) {
    if (force) this._classes.add(cls);
    else this._classes.delete(cls);
  }
  contains(cls) {
    return this._classes.has(cls);
  }
}

function makeEvent(type, extra = {}) {
  return { type, preventDefault() {}, stopPropagation() {}, ...extra };
}

function makeDom() {
  const spanEl = new MockElement('span');
  spanEl.textContent = 'Drag & drop or click to choose a file';

  const fileInput = new MockElement('input', { id: 'file', type: 'file' });
  const dropZone = new MockElement('label', { id: 'drop-zone' });
  dropZone.children.push(spanEl);

  const filenameInput = new MockElement('input', { id: 'filename' });
  const expirySelect = new MockElement('select', { id: 'expiry' });
  expirySelect.value = '';
  const tokenInput = new MockElement('input', { id: 'token', type: 'password' });
  const textInput = new MockElement('textarea', { id: 'text-input' });

  const submitBtn = new MockElement('button', { id: 'submit-btn', type: 'submit' });
  submitBtn.textContent = 'Upload';
  const uploadForm = new MockElement('form', { id: 'upload-form' });
  uploadForm.dataset.mode = 'file';
  uploadForm.children.push(submitBtn);
  const resultDiv = new MockElement('div', { id: 'result' });
  const oneLinkOption = new MockElement('label', { id: 'one-link-option' });
  oneLinkOption.hidden = true;
  // Off here, unlike the page, so the batch tests above keep one card per file
  const oneLink = new MockElement('input', { id: 'one-link', type: 'checkbox' });
  oneLink.checked = false;

  const elements = { 'upload-form': uploadForm, file: fileInput, 'drop-zone': dropZone, filename: filenameInput, expiry: expirySelect, token: tokenInput, 'text-input': textInput, result: resultDiv, 'one-link-option': oneLinkOption, 'one-link': oneLink };

  const document = {
    getElementById(id) { return elements[id] || null; },
    querySelector(sel) {
      if (sel === '[data-result]') return resultDiv;
      return null;
    },
    addEventListener(event, handler) {
      if (!document._listeners[event]) document._listeners[event] = [];
      document._listeners[event].push(handler);
    },
    _listeners: {},
    createElement(tag) { return new MockElement(tag); },
    body: new MockElement('body'),
    execCommand() { return true; },
  };

  return { document, uploadForm, fileInput, dropZone, filenameInput, expirySelect, tokenInput, textInput, resultDiv, spanEl, submitBtn, oneLinkOption, oneLink };
}

const SUCCESS_JSON = {
  success: true,
  code: 'abc',
  filename: 'test.txt',
  size_bytes: 100,
  download_page_url: 'http://localhost/abc',
  raw_download_url: 'http://localhost/raw/abc/test.txt',
  sha256: 'b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9',
  delete_token: 'tok123tok123tok123tok123tok12312',
  delete_url: 'http://localhost/delete/abc?token=tok123tok123tok123tok123tok12312',
};

// Mirrors the subset of XMLHttpRequest that app.js uses. Auto-responds on a
// microtask unless opts.manual, in which case tests drive
// instances[i].upload.onprogress(...) and instances[i].respond(...).
function makeFakeXhrClass(getResponse, manual) {
  const instances = [];
  class FakeXHR {
    constructor() {
      this.upload = {};
      this.requestHeaders = {};
      instances.push(this);
    }
    open(method, url) {
      this.method = method;
      this.url = url;
    }
    setRequestHeader(key, value) {
      this.requestHeaders[key] = value;
    }
    send(body) {
      this.body = body;
      if (!manual) {
        queueMicrotask(() => this.respond());
      }
    }
    respond(reply) {
      const r = reply || getResponse();
      this.status = r.status ?? 200;
      this.responseHeaders = r.headers || {};
      // r.raw simulates a non-JSON reply (e.g. a reverse proxy error page)
      this.responseText = r.raw !== undefined ? r.raw : JSON.stringify(r.json);
      this.onload?.();
    }
    fail() {
      this.onerror?.();
    }
    getResponseHeader(name) {
      return this.responseHeaders?.[name] ?? null;
    }
  }
  FakeXHR.instances = instances;
  return FakeXHR;
}

// opts.expose names top-level consts of app.js to hand back as `exposed`, by
// returning them from the evaluated body, so nothing is exported for tests.
function loadApp(dom, opts = {}) {
  const { document } = dom;
  // Inject globals and evaluate app.js
  const code = readFileSync(new URL('../../static/app.js', import.meta.url), 'utf8');
  const expose = opts.expose ? `\nreturn { ${opts.expose.join(', ')} };` : '';
  const wrapped = new Function('document', 'navigator', 'fetch', 'setTimeout', 'window', 'XMLHttpRequest', code + expose);
  const responses = opts.responses ? [...opts.responses] : [];
  const getResponse = () => (responses.length ? responses.shift() : { status: 200, json: SUCCESS_JSON });
  const FakeXHR = makeFakeXhrClass(getResponse, !!opts.manual);
  const fakeNav = opts.navigator || { clipboard: { writeText: async () => {} } };
  const exposed = wrapped(document, fakeNav, undefined, opts.setTimeout || ((fn) => fn()), opts.window || {}, FakeXHR);
  return {
    exposed,
    instances: FakeXHR.instances,
    getLastFetch: () => {
      const last = FakeXHR.instances[FakeXHR.instances.length - 1];
      if (!last || last.body === undefined) {
        return null;
      }
      return [last.url, { method: last.method, body: last.body, headers: last.requestHeaders }];
    },
  };
}

describe('drag and drop upload', () => {
  let dom, ctx;

  beforeEach(() => {
    dom = makeDom();
    ctx = loadApp(dom);
  });

  it('sets dragging class on dragenter', () => {
    dom.dropZone.dispatchEvent(makeEvent('dragenter'));
    assert.ok(dom.dropZone.classList.contains('dragging'));
  });

  it('sets dragging class on dragover', () => {
    dom.dropZone.dispatchEvent(makeEvent('dragover'));
    assert.ok(dom.dropZone.classList.contains('dragging'));
  });

  it('removes dragging class on dragleave', () => {
    dom.dropZone.classList.add('dragging');
    dom.dropZone.dispatchEvent(makeEvent('dragleave'));
    assert.ok(!dom.dropZone.classList.contains('dragging'));
  });

  it('removes dragging class on dragend', () => {
    dom.dropZone.classList.add('dragging');
    dom.dropZone.dispatchEvent(makeEvent('dragend'));
    assert.ok(!dom.dropZone.classList.contains('dragging'));
  });

  it('accepts dropped file and updates label', () => {
    const file = { name: 'photo.png', size: 1024 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    assert.equal(dom.spanEl.textContent, 'photo.png');
  });

  it('removes dragging class after drop', () => {
    dom.dropZone.classList.add('dragging');
    const file = { name: 'photo.png', size: 1024 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    assert.ok(!dom.dropZone.classList.contains('dragging'));
  });

  it('submits dropped file via fetch', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    // Submit the form
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    // Give the async handler a tick
    await new Promise((r) => setTimeout(r, 10));
    const [url, opts] = ctx.getLastFetch();
    assert.ok(url.includes('name=doc.pdf'));
    assert.equal(opts.method, 'PUT');
    assert.equal(opts.body, file);
  });

  it('prefers filename override for dropped file', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.filenameInput.value = 'custom.pdf';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url] = ctx.getLastFetch();
    assert.ok(url.includes('name=custom.pdf'));
  });

  it('accepts file via file input change', async () => {
    const file = { name: 'input.txt', size: 512 };
    dom.fileInput.files = [file];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    assert.equal(dom.spanEl.textContent, 'input.txt');

    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url, opts] = ctx.getLastFetch();
    assert.ok(url.includes('name=input.txt'));
    assert.equal(opts.body, file);
  });

  it('does not submit without a file', async () => {
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx.getLastFetch(), null);
  });

  it('rejects files exceeding max size', async () => {
    const bigFile = { name: 'huge.bin', size: 300 * 1024 * 1024 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [bigFile] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx.getLastFetch(), null);
    assert.ok(dom.resultDiv.innerHTML.includes('too large'));
  });

  it('reads max file size from the data-max-file-size attribute', async () => {
    const dom2 = makeDom();
    dom2.uploadForm.dataset.maxFileSize = '1024';
    const ctx2 = loadApp(dom2);
    const file = { name: 'small-but-over.bin', size: 2048 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx2.getLastFetch(), null, 'upload must be blocked by the injected limit');
    assert.ok(dom2.resultDiv.innerHTML.includes('too large'));
    assert.ok(dom2.resultDiv.innerHTML.includes('1.0 KB'), 'limit should be human-formatted');
  });

  it('falls back to 200 MB when the attribute is missing', async () => {
    const okFile = { name: 'ok.bin', size: 199 * 1024 * 1024 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [okFile] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.notEqual(ctx.getLastFetch(), null, '199 MB should pass the default limit');
  });

  it('disables submit button during upload', async () => {
    const file = { name: 'f.txt', size: 10 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    // Button should be disabled immediately
    assert.equal(dom.submitBtn.disabled, true);
    assert.equal(dom.submitBtn.textContent, 'Uploading...');
    await new Promise((r) => setTimeout(r, 10));
    // Button should be re-enabled after upload completes
    assert.equal(dom.submitBtn.disabled, false);
    assert.equal(dom.submitBtn.textContent, 'Upload');
  });

  it('renders Page, Raw, SHA-256, and Delete labels in the result block', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const html = dom.resultDiv.innerHTML;
    assert.ok(html.includes('>Page<'), 'should label the page URL row');
    assert.ok(html.includes('>Raw<'), 'should label the raw URL row');
    assert.ok(html.includes('>SHA-256<'), 'should label the sha256 row');
    assert.ok(html.includes('>Delete<'), 'should label the delete URL row');
    // All labels share the same row-label class so they align horizontally
    const labelMatches = html.match(/class="row-label"/g) || [];
    assert.equal(labelMatches.length, 4, 'expected four row-label spans');
  });

  it('names every link field in the result block', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const fields = dom.resultDiv.innerHTML.match(/<input[^>]*>/g) || [];
    const names = fields.map((field) => field.match(/aria-label="([^"]*)"/)?.[1]);
    assert.deepEqual(names, ['Page link', 'Raw link', 'SHA-256', 'Delete link']);
  });

  it('renders the delete link with a copy button', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const html = dom.resultDiv.innerHTML;
    assert.ok(
      html.includes('data-copy="http://localhost/delete/abc?token='),
      'delete URL should be copyable',
    );
  });

  it('opens the download page link in a new tab', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const html = dom.resultDiv.innerHTML;
    assert.ok(html.includes('target="_blank"'), 'download link should open in a new tab');
    assert.ok(html.includes('rel="noopener"'), 'download link should set rel=noopener');
  });

  it('hides the upload form after a successful upload', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    assert.ok(!dom.uploadForm.classList.contains('hidden'), 'form is visible before upload');
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom.uploadForm.classList.contains('hidden'), 'form is hidden after upload');
  });

  it('renders an "Upload another file" button in the result block', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom.resultDiv.innerHTML.includes('data-reset'), 'result should contain a reset button');
  });

  it('restores the form when "Upload another file" is clicked', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom.uploadForm.classList.contains('hidden'));

    // Simulate clicking the [data-reset] button (delegated on document)
    const resetEvent = makeEvent('click', {
      target: { closest: (sel) => (sel === '[data-reset]' ? {} : null) },
    });
    for (const handler of dom.document._listeners.click || []) {
      await handler(resetEvent);
    }

    assert.ok(!dom.uploadForm.classList.contains('hidden'), 'form is visible again');
    assert.ok(dom.resultDiv.classList.contains('hidden'), 'result is hidden');
    assert.equal(dom.resultDiv.innerHTML, '', 'result is cleared');
    assert.equal(dom.spanEl.textContent, 'Drag & drop or click to choose a file', 'drop label restored');
  });

  it('shows a progress bar while uploading', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });
    const file = { name: 'big.bin', size: 1024 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom2.resultDiv.innerHTML.includes('<progress'), 'progress element shown during upload');
    assert.ok(dom2.resultDiv.innerHTML.includes('big.bin'));

    ctx2.instances[0].respond();
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom2.resultDiv.innerHTML.includes('Uploaded'), 'result panel replaces progress');
  });

  it('updates transferred bytes on progress events', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });
    const file = { name: 'big.bin', size: 1024 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    ctx2.instances[0].upload.onprogress({ lengthComputable: true, loaded: 512, total: 1024 });
    assert.ok(dom2.resultDiv.innerHTML.includes('50%'), 'percentage reflects progress');
    assert.ok(dom2.resultDiv.innerHTML.includes('512 B / 1.0 KB'), 'transferred/total shown');

    ctx2.instances[0].respond();
  });

  // Guards the redraw budget: xhr fires progress per network chunk, and each
  // redraw re-parses every finished card in the panel.
  it('redraws only when the displayed percentage changes', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });

    // Count innerHTML writes on the result panel.
    let writes = 0;
    let stored = '';
    Object.defineProperty(dom2.resultDiv, 'innerHTML', {
      configurable: true,
      get: () => stored,
      set: (value) => {
        stored = value;
        writes += 1;
      },
    });

    const file = { name: 'chunky.bin', size: 10000 };
    dom2.dropZone.dispatchEvent(makeEvent('drop', { dataTransfer: { files: [file] } }));
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    const before = writes;
    // 40 events that all land on 1% — the user sees no change.
    for (let loaded = 100; loaded < 140; loaded += 1) {
      ctx2.instances[0].upload.onprogress({ lengthComputable: true, loaded, total: 10000 });
    }
    assert.equal(writes - before, 1, `expected one redraw for one percentage, got ${writes - before}`);

    // Crossing into 2% must still redraw.
    ctx2.instances[0].upload.onprogress({ lengthComputable: true, loaded: 200, total: 10000 });
    assert.equal(writes - before, 2);
    assert.ok(dom2.resultDiv.innerHTML.includes('2%'), 'the new percentage should be shown');

    ctx2.instances[0].respond();
  });

  it('shows the server error message when the response is not success', async () => {
    const dom2 = makeDom();
    loadApp(dom2, {
      responses: [
        { status: 413, json: { success: false, error: { message: 'File exceeds the configured size limit.' } } },
      ],
    });
    const file = { name: 'big.bin', size: 1024 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom2.resultDiv.innerHTML.includes('File exceeds the configured size limit.'));
    assert.ok(!dom2.uploadForm.classList.contains('hidden'), 'form stays visible on failure');
  });

  it('shows "Unexpected server response" when the reply is not JSON', async () => {
    // What a reverse proxy's auth middleware produces when it intercepts
    // the request: its own HTML error page instead of DKSend's JSON
    const dom2 = makeDom();
    loadApp(dom2, {
      responses: [{ status: 401, raw: '<html><body>401 Unauthorized</body></html>' }],
    });
    const file = { name: 'f.txt', size: 10 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom2.resultDiv.innerHTML.includes('Unexpected server response'));
    assert.ok(!dom2.uploadForm.classList.contains('hidden'), 'form stays visible');
  });

  it('shows a network error message when the request keeps failing', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });
    const file = { name: 'f.txt', size: 10 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    // The first try and its three retries
    for (let attempt = 0; attempt < 4; attempt++) {
      await new Promise((r) => setTimeout(r, 10));
      ctx2.instances[attempt].fail();
    }
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx2.instances.length, 4);
    assert.ok(dom2.resultDiv.innerHTML.includes('Network error'));
  });

  it('embeds a QR code for the download page url in the result block', async () => {
    const dom2 = makeDom();
    let receivedText = null;
    const fakeQrcode = () => ({
      addData(text) { receivedText = text; },
      make() {},
      createSvgTag: () => '<svg data-fake-qr="1"></svg>',
    });
    loadApp(dom2, { window: { qrcode: fakeQrcode } });
    const file = { name: 'doc.pdf', size: 2048 };
    dom2.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom2.resultDiv.innerHTML.includes('qr-block'));
    assert.ok(dom2.resultDiv.innerHTML.includes('data-fake-qr'));
    assert.equal(receivedText, 'http://localhost/abc', 'QR encodes the download page url');
  });

  it('renders an empty QR block when the qr library is missing', async () => {
    const file = { name: 'doc.pdf', size: 2048 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(dom.resultDiv.innerHTML.includes('class="qr-block"'), 'block present');
    assert.ok(!dom.resultDiv.innerHTML.includes('<svg'), 'no svg without the library');
  });

  it('sends the X-Upload-Token header when the token field is filled', async () => {
    const file = { name: 'f.txt', size: 10 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.tokenInput.value = 's3cret';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [, opts] = ctx.getLastFetch();
    // Not Authorization: reverse-proxy auth middleware intercepts that
    assert.equal(opts.headers['X-Upload-Token'], 's3cret');
    assert.equal(opts.headers['Authorization'], undefined);
  });

  it('sends no token header when the token field is empty', async () => {
    const file = { name: 'f.txt', size: 10 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [, opts] = ctx.getLastFetch();
    assert.equal(opts.headers['X-Upload-Token'], undefined);
  });

  function dispatchPaste(targetDom, files, spy = {}) {
    const event = {
      type: 'paste',
      clipboardData: { files },
      preventDefault() { spy.prevented = true; },
    };
    for (const handler of targetDom.document._listeners.paste || []) {
      handler(event);
    }
    return spy;
  }

  it('pasting a file selects it and updates the drop label', () => {
    const file = { name: 'ignored.png', size: 100, type: 'image/png' };
    dispatchPaste(dom, [file]);
    assert.ok(dom.spanEl.textContent.startsWith('pasted-'), `label is ${dom.spanEl.textContent}`);
    assert.ok(dom.spanEl.textContent.endsWith('.png'));
  });

  // Pasting a file while in text mode used to update selectedFiles and the
  // hidden drop label, then submit ignored it because dataset.mode was 'text'.
  it('pasting a file while in text mode switches back to file mode', () => {
    dom.uploadForm.dataset.mode = 'text';
    const file = { name: 'shot.png', size: 100, type: 'image/png' };
    dispatchPaste(dom, [file]);
    assert.equal(dom.uploadForm.dataset.mode, 'file', 'a pasted file must not be ignored');
    assert.ok(dom.spanEl.textContent.startsWith('pasted-'));
  });

  it('pasted image upload uses a generated mime-derived filename', async () => {
    const file = { name: 'ignored.png', size: 100, type: 'image/png' };
    dispatchPaste(dom, [file]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url] = ctx.getLastFetch();
    assert.ok(url.includes('name=pasted-'), `url is ${url}`);
    assert.ok(url.includes('.png'));
  });

  it('text paste does not steal the selection', () => {
    const spy = dispatchPaste(dom, [], {});
    assert.notEqual(spy.prevented, true, 'preventDefault must not run for text pastes');
    assert.equal(dom.spanEl.textContent, 'Drag & drop or click to choose a file');
  });

  it('selecting multiple files updates the label to a count', () => {
    dom.fileInput.files = [
      { name: 'a.txt', size: 10 },
      { name: 'b.txt', size: 20 },
    ];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    assert.equal(dom.spanEl.textContent, '2 files selected');
  });

  it('disables the filename override for multiple files and re-enables for one', () => {
    dom.fileInput.files = [
      { name: 'a.txt', size: 10 },
      { name: 'b.txt', size: 20 },
    ];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    assert.equal(dom.filenameInput.disabled, true);

    dom.fileInput.files = [{ name: 'solo.txt', size: 10 }];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    assert.equal(dom.filenameInput.disabled, false);
  });

  it('uploads multiple files sequentially', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });
    dom2.fileInput.files = [
      { name: 'a.txt', size: 10 },
      { name: 'b.txt', size: 20 },
    ];
    dom2.fileInput.dispatchEvent(makeEvent('change'));
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    assert.equal(ctx2.instances.length, 1, 'second upload must wait for the first');
    assert.ok(ctx2.instances[0].url.includes('name=a.txt'));

    ctx2.instances[0].respond();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx2.instances.length, 2, 'second upload starts after the first finishes');
    assert.ok(ctx2.instances[1].url.includes('name=b.txt'));

    ctx2.instances[1].respond();
    await new Promise((r) => setTimeout(r, 10));
    const cards = dom2.resultDiv.innerHTML.match(/class="file-card"/g) || [];
    assert.equal(cards.length, 2, 'one card per file');
    assert.ok(dom2.resultDiv.innerHTML.includes('<h3>Uploaded</h3>'));
  });

  it('applies the filename override only to a single file', async () => {
    const dom2 = makeDom();
    const ctx2 = loadApp(dom2, { manual: true });
    dom2.filenameInput.value = 'custom.txt';
    dom2.fileInput.files = [
      { name: 'a.txt', size: 10 },
      { name: 'b.txt', size: 20 },
    ];
    dom2.fileInput.dispatchEvent(makeEvent('change'));
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(ctx2.instances[0].url.includes('name=a.txt'), 'per-file name kept for batches');
    assert.ok(!ctx2.instances[0].url.includes('custom.txt'));
    ctx2.instances[0].respond();
  });

  it('continues after a per-file failure and renders an error card', async () => {
    const dom2 = makeDom();
    loadApp(dom2, {
      responses: [
        { status: 413, json: { success: false, error: { message: 'too big' } } },
        { status: 201, json: SUCCESS_JSON },
      ],
    });
    dom2.fileInput.files = [
      { name: 'fails.bin', size: 10 },
      { name: 'works.txt', size: 10 },
    ];
    dom2.fileInput.dispatchEvent(makeEvent('change'));
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const html = dom2.resultDiv.innerHTML;
    assert.ok(html.includes('file-card-error'), 'failed file gets an error card');
    assert.ok(html.includes('too big'));
    assert.ok(html.includes('Open download page'), 'successful file still gets its card');
    assert.ok(dom2.uploadForm.classList.contains('hidden'), 'form hides when at least one succeeded');
  });

  it('keeps the form visible when every file fails', async () => {
    const dom2 = makeDom();
    loadApp(dom2, {
      responses: [
        { status: 413, json: { success: false, error: { message: 'too big' } } },
        { status: 413, json: { success: false, error: { message: 'too big' } } },
      ],
    });
    dom2.fileInput.files = [
      { name: 'a.bin', size: 10 },
      { name: 'b.bin', size: 10 },
    ];
    dom2.fileInput.dispatchEvent(makeEvent('change'));
    dom2.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(!dom2.uploadForm.classList.contains('hidden'));
    assert.ok(!dom2.resultDiv.innerHTML.includes('<h3>Uploaded</h3>'));
  });

  it('shares typed text in text mode with the default name', async () => {
    dom.uploadForm.dataset.mode = 'text';
    dom.textInput.value = 'hello shared note';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url, opts] = ctx.getLastFetch();
    assert.ok(url.includes('name=note.txt'), `url was ${url}`);
    assert.equal(opts.method, 'PUT');
    assert.ok(opts.body, 'a body blob should be sent');
  });

  it('honors the filename override in text mode', async () => {
    dom.uploadForm.dataset.mode = 'text';
    dom.textInput.value = 'config contents';
    dom.filenameInput.value = 'config.yaml';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url] = ctx.getLastFetch();
    assert.ok(url.includes('name=config.yaml'), `url was ${url}`);
  });

  it('does not submit empty text in text mode', async () => {
    dom.uploadForm.dataset.mode = 'text';
    dom.textInput.value = '   \n  ';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(ctx.getLastFetch(), null, 'whitespace-only text must not upload');
  });

  it('includes expiry in upload request', async () => {
    const file = { name: 'f.txt', size: 10 };
    dom.dropZone.dispatchEvent(
      makeEvent('drop', { dataTransfer: { files: [file] } }),
    );
    dom.expirySelect.value = '30m';
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));
    const [url] = ctx.getLastFetch();
    assert.ok(url.includes('expires=30m'));
  });
});

describe('one link for many files', () => {
  const COLLECTION_JSON = {
    success: true,
    code: 'col123',
    page_url: 'http://localhost/col123',
    zip_url: 'http://localhost/zip/col123',
    delete_token: 'coltokcoltokcoltokcoltokcoltok12',
    delete_url: 'http://localhost/delete/col123?token=coltokcoltokcoltokcoltokcoltok12',
    expires_at: '2026-12-30T00:00:00+00:00',
    expires_in_seconds: 86400,
    warning: null,
  };
  const fileJson = (name, size) => ({ ...SUCCESS_JSON, filename: name, size_bytes: size, download_page_url: `http://localhost/${name}` });
  const tick = () => new Promise((r) => setTimeout(r, 10));

  const pick = (dom, files) => {
    dom.fileInput.files = files;
    dom.fileInput.dispatchEvent(makeEvent('change'));
  };

  it('offers the option only once more than one file is picked', () => {
    const dom = makeDom();
    loadApp(dom);
    pick(dom, [{ name: 'a.txt', size: 1 }, { name: 'b.txt', size: 1 }]);
    assert.equal(dom.oneLinkOption.hidden, false);
    pick(dom, [{ name: 'a.txt', size: 1 }]);
    assert.equal(dom.oneLinkOption.hidden, true);
  });

  it('creates a collection, then puts each file into it with its token', async () => {
    const dom = makeDom();
    const ctx = loadApp(dom, {
      responses: [
        { status: 201, json: COLLECTION_JSON },
        { status: 201, json: fileJson('a.txt', 10) },
        { status: 201, json: fileJson('b.txt', 20) },
      ],
    });
    dom.oneLink.checked = true;
    dom.expirySelect.value = '1h';
    dom.tokenInput.value = 'up-token';
    pick(dom, [{ name: 'a.txt', size: 10 }, { name: 'b.txt', size: 20 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();

    const [create, first, second] = ctx.instances;
    assert.equal(create.method, 'POST');
    assert.equal(create.url, '/collections?expires=1h');
    assert.equal(create.requestHeaders['X-Upload-Token'], 'up-token');
    for (const [xhr, name] of [[first, 'a.txt'], [second, 'b.txt']]) {
      assert.equal(xhr.method, 'PUT');
      assert.ok(xhr.url.includes(`name=${name}`) && xhr.url.includes('collection=col123'), xhr.url);
      assert.ok(!xhr.url.includes('expires='), 'a member expires with its collection');
      assert.equal(xhr.requestHeaders['X-Collection-Token'], COLLECTION_JSON.delete_token);
      assert.equal(xhr.requestHeaders['X-Upload-Token'], 'up-token');
    }
  });

  it('shows one card: the link, its QR, Delete all with its note, and the files folded below', async () => {
    const dom = makeDom();
    loadApp(dom, {
      window: { qrcode: () => ({ addData() {}, make() {}, createSvgTag: () => '<svg data-test="qr"></svg>' }) },
      responses: [
        { status: 201, json: COLLECTION_JSON },
        { status: 201, json: fileJson('a.txt', 10) },
        { status: 413, json: { success: false, error: { message: 'too big' } } },
        { status: 201, json: fileJson('c.txt', 30) },
      ],
    });
    dom.oneLink.checked = true;
    pick(dom, [{ name: 'a.txt', size: 10 }, { name: 'b.bin', size: 20 }, { name: 'c.txt', size: 30 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();

    const html = dom.resultDiv.innerHTML;
    assert.equal((html.match(/class="file-card"/g) || []).length, 1, 'one card for the batch');
    assert.ok(html.includes('<h3>Uploaded</h3>'));
    assert.ok(html.includes('<strong>2 files</strong> (40 B), one link'), html);
    assert.ok(html.includes('data-copy="http://localhost/col123"'), 'the collection link is copyable');
    assert.ok(html.includes('data-test="qr"'), 'the card has a QR code');
    assert.ok(html.includes('>Delete all<') && html.includes(`data-copy="${COLLECTION_JSON.delete_url}"`));
    assert.ok(html.includes('Anyone with the Delete all link can delete every file here.'));
    assert.ok(/<details class="file-results">\s*<summary>3 files · <span class="notice-danger">1 failed<\/span><\/summary>/.test(html), html);
    const listed = html.slice(html.indexOf('<ul>'));
    assert.ok(listed.indexOf('b.bin') < listed.indexOf('a.txt'), 'failures first');
    assert.ok(listed.includes('too big'), 'with their reason');
    assert.ok(dom.uploadForm.classList.contains('hidden'));
  });

  it("names the card's link fields and lists a Delete link for each file that landed", async () => {
    const dom = makeDom();
    loadApp(dom, {
      responses: [
        { status: 201, json: COLLECTION_JSON },
        { status: 201, json: { ...fileJson('a.txt', 10), delete_url: 'http://localhost/delete/aaa?token=t1' } },
        { status: 413, json: { success: false, error: { message: 'too big' } } },
      ],
    });
    dom.oneLink.checked = true;
    pick(dom, [{ name: 'a.txt', size: 10 }, { name: 'b.bin', size: 20 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();

    const html = dom.resultDiv.innerHTML;
    assert.ok(html.includes(`readonly aria-label="Page link" value="${COLLECTION_JSON.page_url}"`), html);
    assert.ok(html.includes(`readonly aria-label="Delete all link" value="${COLLECTION_JSON.delete_url}"`), html);
    assert.ok(
      html.includes('<a class="file-delete" href="http://localhost/delete/aaa?token=t1" target="_blank" rel="noopener" aria-label="Delete a.txt">Delete</a>'),
      html,
    );
    assert.ok(!html.includes('aria-label="Delete b.bin"'), 'a failed file has nothing to delete');
  });

  it('keeps separate links when the option is off', async () => {
    const dom = makeDom();
    const ctx = loadApp(dom);
    pick(dom, [{ name: 'a.txt', size: 10 }, { name: 'b.txt', size: 20 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();
    assert.ok(ctx.instances.every((xhr) => xhr.method === 'PUT' && !xhr.url.includes('collection=')));
    assert.equal((dom.resultDiv.innerHTML.match(/class="file-card"/g) || []).length, 2);
  });

  it('stops, with the reason, when the collection cannot be made', async () => {
    const dom = makeDom();
    const ctx = loadApp(dom, {
      responses: [{ status: 401, json: { success: false, error: { message: 'This server requires an upload token.' } } }],
    });
    dom.oneLink.checked = true;
    pick(dom, [{ name: 'a.txt', size: 10 }, { name: 'b.txt', size: 20 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();
    assert.equal(ctx.instances.length, 1, 'no file is sent');
    assert.ok(dom.resultDiv.innerHTML.includes('This server requires an upload token.'));
    assert.ok(!dom.uploadForm.classList.contains('hidden'));
  });

  it('keeps the form when every file of the collection fails', async () => {
    const dom = makeDom();
    loadApp(dom, {
      responses: [
        { status: 201, json: COLLECTION_JSON },
        { status: 413, json: { success: false, error: { message: 'too big' } } },
        { status: 413, json: { success: false, error: { message: 'also too big' } } },
      ],
    });
    dom.oneLink.checked = true;
    pick(dom, [{ name: 'a.bin', size: 10 }, { name: 'b.bin', size: 20 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();
    const html = dom.resultDiv.innerHTML;
    assert.ok(html.includes('too big') && html.includes('also too big'));
    assert.ok(!html.includes('<h3>Uploaded</h3>'));
    assert.ok(!dom.uploadForm.classList.contains('hidden'));
  });

  it('waits out Retry-After on a 429, says so, and sends the file again', async () => {
    const dom = makeDom();
    const delays = [];
    const shown = [];
    const ctx = loadApp(dom, {
      manual: true,
      setTimeout: (fn, ms) => {
        delays.push(ms);
        shown.push(dom.resultDiv.innerHTML);
        fn();
      },
    });
    pick(dom, [{ name: 'a.txt', size: 10 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    ctx.instances[0].respond({ status: 429, headers: { 'Retry-After': '3' }, json: { success: false } });
    await new Promise((r) => queueMicrotask(r));
    await new Promise((r) => queueMicrotask(r));
    assert.equal(ctx.instances.length, 2, 'the same file goes again');
    assert.equal(ctx.instances[1].url, ctx.instances[0].url);
    assert.ok(delays.includes(3000), `waited ${delays}`);
    assert.ok(shown.some((html) => html.includes('Waiting for the server…') && html.includes('in 3 s')), shown.join('\n'));
    ctx.instances[1].respond({ status: 201, json: SUCCESS_JSON });
    await new Promise((r) => queueMicrotask(r));
    await new Promise((r) => queueMicrotask(r));
    assert.ok(dom.resultDiv.innerHTML.includes('<h3>Uploaded</h3>'));
  });

  it('sends a file again after a dropped connection, waiting 1, 2, then 4 seconds', async () => {
    const dom = makeDom();
    const delays = [];
    const shown = [];
    const ctx = loadApp(dom, {
      manual: true,
      setTimeout: (fn, ms) => {
        delays.push(ms);
        shown.push(dom.resultDiv.innerHTML);
        fn();
      },
    });
    pick(dom, [{ name: 'a.txt', size: 10 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    for (let attempt = 0; attempt < 3; attempt++) {
      ctx.instances[attempt].fail();
      await new Promise((r) => queueMicrotask(r));
      await new Promise((r) => queueMicrotask(r));
    }
    assert.equal(ctx.instances.length, 4, 'the same file goes again each time');
    assert.ok(ctx.instances.every((xhr) => xhr.url === ctx.instances[0].url));
    assert.deepEqual(delays, [1000, 2000, 4000]);
    assert.ok(shown.every((html) => html.includes('The connection dropped. Retrying a.txt in')), shown.join('\n'));
    ctx.instances[3].respond({ status: 201, json: SUCCESS_JSON });
    await new Promise((r) => queueMicrotask(r));
    await new Promise((r) => queueMicrotask(r));
    assert.ok(dom.resultDiv.innerHTML.includes('<h3>Uploaded</h3>'));
  });

  it('gives up on a file after ten refusals', async () => {
    const dom = makeDom();
    const refused = { status: 429, headers: { 'Retry-After': '1' }, json: { success: false } };
    const ctx = loadApp(dom, { responses: Array(10).fill(refused) });
    pick(dom, [{ name: 'a.txt', size: 10 }]);
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await tick();
    assert.equal(ctx.instances.length, 10);
    assert.ok(dom.resultDiv.innerHTML.includes('Too many requests. Try again shortly.'));
  });
});

describe('upload.html template', () => {
  it('offers one link for all files, on by default and hidden until a batch is picked', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.includes('<label class="check-row" id="one-link-option" hidden>'));
    assert.ok(html.includes('<input type="checkbox" id="one-link" checked>'));
  });

  it('file input does not have required attribute', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    // The file input should not be required so drag-and-drop works
    assert.ok(!html.match(/<input[^>]*type="file"[^>]*required/),
      'file input must not have required attribute');
  });

  it('has drop-zone element', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.includes('id="drop-zone"'));
  });

  it('has upload form', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.includes('id="upload-form"'));
  });

  it('keeps the CLI quickstart docs and drops the Raw downloads blurb', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.includes('CLI quickstart'), 'CLI quickstart should remain');
    assert.ok(!html.includes('Raw downloads'), 'Raw downloads section should be removed');
  });

  it('injects expiry options from the server', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(
      /\{%\s*for choice in expiry_choices\s*%\}/.test(html),
      'expiry options come from server config',
    );
    assert.ok(!html.includes('value="30m"'), 'no hardcoded expiry options');
  });

  it('exposes the configured max file size on the form', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(/data-max-file-size="\{\{\s*max_file_size\s*\}\}"/.test(html));
  });

  it('file input allows multiple files', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(/<input[^>]*type="file"[^>]*multiple/.test(html));
  });

  it('has a File/Text mode toggle and a text input, defaulting to file', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.includes('data-mode="file"'), 'form defaults to file mode');
    assert.ok(html.includes('data-mode-set="text"'), 'text tab present');
    assert.ok(html.includes('id="text-input"'), 'textarea present');
  });

  it('loads the QR library before app.js', () => {
    const html = readFileSync(new URL('../../templates/upload.html', import.meta.url), 'utf8');
    assert.ok(html.indexOf('/static/qr.js') !== -1);
    assert.ok(html.indexOf('/static/qr.js') < html.indexOf('/static/app.js'));
  });

  it('download page has a QR placeholder and the QR library', () => {
    const html = readFileSync(new URL('../../templates/download.html', import.meta.url), 'utf8');
    assert.ok(/data-qr="\{\{\s*download_page_url\s*\}\}"/.test(html));
    assert.ok(html.indexOf('/static/qr.js') !== -1);
    assert.ok(html.indexOf('/static/qr.js') < html.indexOf('/static/app.js'));
  });
});

describe('interpolated values are escaped', () => {
  const HOSTILE = '<img src=x onerror=alert(1)>.txt';

  it('a hostile filename is escaped in the result card', async () => {
    const dom = makeDom();
    loadApp(dom, {
      responses: [{ status: 200, json: { ...SUCCESS_JSON, filename: HOSTILE } }],
    });
    dom.fileInput.files = [{ name: HOSTILE, size: 10 }];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    const html = dom.resultDiv.innerHTML;
    assert.ok(!html.includes('<img src=x'), `raw markup must not reach the DOM: ${html}`);
    assert.ok(html.includes('&lt;img src=x'), 'the name should still be shown, escaped');
  });

  it('a hostile filename is escaped in an error card', async () => {
    const dom = makeDom();
    loadApp(dom, {
      responses: [{ status: 500, json: { success: false, error: { message: '<b>boom</b>' } } }],
    });
    dom.fileInput.files = [{ name: HOSTILE, size: 10 }];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    const html = dom.resultDiv.innerHTML;
    assert.ok(!html.includes('<img src=x'), 'filename must be escaped');
    assert.ok(!html.includes('<b>boom</b>'), 'the server message must be escaped too');
    assert.ok(html.includes('&lt;b&gt;boom'), 'and still be readable');
  });

  it('a quote in a filename cannot break out of an attribute', async () => {
    const dom = makeDom();
    const nasty = 'a" onmouseover="alert(1)';
    loadApp(dom, {
      responses: [
        { status: 200, json: { ...SUCCESS_JSON, download_page_url: `http://x/${nasty}` } },
      ],
    });
    dom.fileInput.files = [{ name: 'q.txt', size: 10 }];
    dom.fileInput.dispatchEvent(makeEvent('change'));
    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await new Promise((r) => setTimeout(r, 10));

    assert.ok(
      !dom.resultDiv.innerHTML.includes('onmouseover="'),
      'a bare quote must not terminate the attribute',
    );
  });
});

describe('copy button feedback', () => {
  const pending = [];
  const { setButtonState } = loadApp(makeDom(), {
    expose: ['setButtonState'],
    setTimeout: (fn) => pending.push(fn),
  }).exposed;
  const restore = () => pending.splice(0).forEach((fn) => fn());
  const button = (text, ariaLabel) => {
    const el = new MockElement('button');
    el.textContent = text;
    if (ariaLabel) el.setAttribute('aria-label', ariaLabel);
    return el;
  };

  it('puts the status in an aria-label too, then restores both', () => {
    for (const [ok, status] of [[true, 'Copied!'], [false, 'Copy failed']]) {
      const copy = button('Copy', 'Copy text');
      setButtonState(copy, ok);
      assert.equal(copy.textContent, status);
      assert.equal(copy.getAttribute('aria-label'), status);
      restore();
      assert.equal(copy.textContent, 'Copy');
      assert.equal(copy.getAttribute('aria-label'), 'Copy text');
    }
  });

  it('restores the original name after a second click mid-status', () => {
    const copy = button('Copy', 'Copy text');
    setButtonState(copy, true);
    setButtonState(copy, true);
    restore();
    assert.equal(copy.textContent, 'Copy');
    assert.equal(copy.getAttribute('aria-label'), 'Copy text');
  });

  it('leaves a button without an aria-label without one', () => {
    const copy = button('Copy');
    setButtonState(copy, true);
    restore();
    assert.equal(copy.getAttribute('aria-label'), null);
  });
});

describe('relative upload time', () => {
  const { relativeTimeText } = loadApp(makeDom(), { expose: ['relativeTimeText'] }).exposed;
  const now = Date.parse('2026-12-28T12:00:00Z');
  const ago = (seconds) => relativeTimeText(now - seconds * 1000, now);

  it('reads anything under a minute as just now', () => {
    assert.equal(ago(0), 'just now');
    assert.equal(ago(59), 'just now');
  });

  it('counts minutes from 60 seconds, singular then plural', () => {
    assert.equal(ago(60), '1 minute ago');
    assert.equal(ago(119), '1 minute ago');
    assert.equal(ago(120), '2 minutes ago');
    assert.equal(ago(59 * 60 + 59), '59 minutes ago');
  });

  it('counts hours from 60 minutes', () => {
    assert.equal(ago(60 * 60), '1 hour ago');
    assert.equal(ago(2 * 60 * 60), '2 hours ago');
    assert.equal(ago(24 * 60 * 60 - 1), '23 hours ago');
  });

  it('counts days from 24 hours', () => {
    assert.equal(ago(24 * 60 * 60), 'yesterday');
    assert.equal(ago(2 * 24 * 60 * 60), '2 days ago');
    assert.equal(ago(30 * 24 * 60 * 60), '30 days ago');
  });

  it('reads a time in the future, from clock skew, as just now', () => {
    assert.equal(ago(-5), 'just now');
    assert.equal(ago(-3 * 60 * 60), 'just now');
  });

  it('takes the Date the page parses from the datetime attribute', () => {
    assert.equal(relativeTimeText(new Date(now - 5 * 60 * 1000), now), '5 minutes ago');
  });

  it('gives null for an invalid date', () => {
    assert.equal(relativeTimeText(new Date('not a date'), now), null);
  });
});

describe('download page upload time', () => {
  const loadWithTimes = (times) => {
    const dom = makeDom();
    dom.document.querySelectorAll = (sel) => (sel === 'time[datetime]' ? times : []);
    loadApp(dom);
  };
  const SERVER_TEXT = '28 Dec 2026, 05:46 UTC';

  it('replaces the UTC text with relative time, and the local time as its title', () => {
    const dateTime = new Date(Date.now() - 5 * 60 * 1000).toISOString();
    const time = { dateTime, textContent: SERVER_TEXT, title: '' };
    loadWithTimes([time]);
    assert.equal(time.textContent, '5 minutes ago');
    assert.equal(time.title, new Date(dateTime).toLocaleString());
  });

  it('keeps the server text when the datetime does not parse', () => {
    const time = { dateTime: 'garbage', textContent: SERVER_TEXT, title: '' };
    loadWithTimes([time]);
    assert.equal(time.textContent, SERVER_TEXT);
    assert.equal(time.title, '');
  });
});

describe('a share arriving from the system Share menu', () => {
  const { SHARE_CACHE_PREFIX, SHARE_INDEX } = loadApp(makeDom(), { expose: ['SHARE_CACHE_PREFIX', 'SHARE_INDEX'] }).exposed;
  const ID = '1767000000000-0a1b2c3d';
  const settle = () => new Promise((resolve) => setTimeout(resolve, 10));
  // The share loads asynchronously, and the first Blob round trip can be slow
  const until = async (condition) => {
    for (let waited = 0; !condition() && waited < 2000; waited += 10) {
      await settle();
    }
  };

  // Cache Storage holding a share under ID, the way sw.js leaves it
  const storedShare = ({ files = [], title = '', text = '', url = '' }) => {
    const entries = new Map();
    const index = { title, text, url, files: [] };
    files.forEach((file, i) => {
      const key = `/share-target/file/${i}`;
      entries.set(key, file);
      index.files.push({ key, name: file.name, type: file.type });
    });
    entries.set(SHARE_INDEX, new Blob([JSON.stringify(index)]));
    const storage = {
      names: new Set([SHARE_CACHE_PREFIX + ID]),
      async has(name) {
        return storage.names.has(name);
      },
      async open(name) {
        storage.names.add(name);
        return { match: async (key) => (name === SHARE_CACHE_PREFIX + ID && entries.has(key) ? new Response(entries.get(key)) : undefined) };
      },
      async delete(name) {
        return storage.names.delete(name);
      },
    };
    return storage;
  };

  const arrive = async (search, caches, loaded) => {
    const dom = makeDom();
    const replaced = [];
    const window = { location: { search }, history: { replaceState: (...args) => replaced.push(args) }, caches };
    loadApp(dom, { window });
    await (loaded ? until(() => loaded(dom)) : settle());
    return { dom, replaced };
  };
  const labelChanged = (dom) => dom.spanEl.textContent !== 'Drag & drop or click to choose a file';
  const noticeShown = (dom) => dom.resultDiv.innerHTML !== '';

  it('preselects shared files for upload, names kept, and cleans the URL', async () => {
    const caches = storedShare({ files: [new File(['one'], 'IMG_0001.jpg', { type: 'image/jpeg' }), new File(['two'], 'IMG_0002.jpg', { type: 'image/jpeg' })] });
    const { dom, replaced } = await arrive(`?shared=${ID}`, caches, labelChanged);
    assert.equal(dom.uploadForm.dataset.mode, 'file');
    assert.equal(dom.spanEl.textContent, '2 files selected');
    assert.ok(dom.filenameInput.disabled, 'two files keep their own names');
    assert.deepEqual(replaced, [[null, '', '/']]);
    assert.equal(caches.names.size, 0, 'the stored share is cleared');
  });

  it('uploads nothing until the sender presses Upload, then sends the shared bytes', async () => {
    const dom = makeDom();
    const window = { location: { search: `?shared=${ID}` }, history: { replaceState() {} }, caches: storedShare({ files: [new File(['photo bytes'], 'IMG_0001.jpg', { type: 'image/jpeg' })] }) };
    const ctx = loadApp(dom, { window });
    await until(() => labelChanged(dom));
    assert.equal(ctx.instances.length, 0);
    assert.equal(dom.spanEl.textContent, 'IMG_0001.jpg');

    dom.uploadForm.dispatchEvent(makeEvent('submit'));
    await until(() => ctx.getLastFetch());
    const [url, { method, body }] = ctx.getLastFetch();
    assert.equal(method, 'PUT');
    assert.match(url, /name=IMG_0001\.jpg/);
    assert.equal(await body.text(), 'photo bytes');
  });

  it('puts shared text, title and link into Text mode', async () => {
    const caches = storedShare({ title: 'Example', text: 'Have a look', url: 'https://example.com/a' });
    const { dom, replaced } = await arrive(`?shared=${ID}`, caches, (page) => page.uploadForm.dataset.mode === 'text');
    assert.equal(dom.uploadForm.dataset.mode, 'text');
    assert.equal(dom.textInput.value, 'Example\nHave a look\nhttps://example.com/a');
    assert.equal(dom.spanEl.textContent, 'Drag & drop or click to choose a file');
    assert.deepEqual(replaced, [[null, '', '/']]);
  });

  it('takes only the share its own id names', async () => {
    const caches = storedShare({ files: [new File(['x'], 'mine.txt')] });
    const { dom } = await arrive('?shared=1767000000001-ffffffff', caches, noticeShown);
    assert.equal(dom.spanEl.textContent, 'Drag & drop or click to choose a file');
    assert.ok(caches.names.has(SHARE_CACHE_PREFIX + ID), "another page's share is left for it");
    assert.equal(caches.names.size, 1, 'no cache is made for an id with nothing stored');
  });

  it('selects files shared with text and says the text is left out', async () => {
    const caches = storedShare({ files: [new File(['png'], 'shot.png', { type: 'image/png' })], text: 'https://example.com/a' });
    const { dom } = await arrive(`?shared=${ID}`, caches, noticeShown);
    assert.equal(dom.uploadForm.dataset.mode, 'file');
    assert.equal(dom.spanEl.textContent, 'shot.png');
    assert.match(dom.resultDiv.innerHTML, /class="notice-warn" role="alert"/);
    assert.match(dom.resultDiv.innerHTML, /text shared with them is left out/);
  });

  it('says why when the worker could not store the share', async () => {
    const { dom, replaced } = await arrive('?shared=failed', storedShare({}), noticeShown);
    assert.match(dom.resultDiv.innerHTML, /role="alert"/);
    assert.match(dom.resultDiv.innerHTML, /bigger than the storage/);
    assert.ok(!dom.resultDiv.classList.contains('hidden'));
    assert.deepEqual(replaced, [[null, '', '/']]);
  });

  it('says why when no worker caught the share', async () => {
    const { dom } = await arrive('?shared=unavailable', storedShare({}), noticeShown);
    assert.match(dom.resultDiv.innerHTML, /Share again/);
  });

  it('reads a failure into an unreadable store', async () => {
    const broken = { has: async () => { throw new Error('SecurityError'); } };
    const { dom } = await arrive(`?shared=${ID}`, broken, noticeShown);
    assert.match(dom.resultDiv.innerHTML, /couldn&#39;t keep what you shared/);
  });

  it('leaves a page without ?shared= alone', async () => {
    const caches = storedShare({ files: [new File(['x'], 'x.txt')] });
    const { dom, replaced } = await arrive('', caches);
    assert.deepEqual(replaced, []);
    assert.equal(dom.spanEl.textContent, 'Drag & drop or click to choose a file');
    assert.equal(dom.resultDiv.innerHTML, '');
    assert.equal(caches.names.size, 1, 'a share is taken only on arrival');
  });

  it('registers the worker where the browser has them, and never throws where it does not', async () => {
    const registered = [];
    const navigator = { serviceWorker: { register: async (url) => { registered.push(url); throw new Error('blocked'); } } };
    loadApp(makeDom(), { navigator });
    await settle();
    assert.deepEqual(registered, ['/sw.js']);
    assert.doesNotThrow(() => loadApp(makeDom(), { navigator: {} }));
  });
});
