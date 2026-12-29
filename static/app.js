const uploadForm = document.getElementById('upload-form');
const result = document.querySelector('[data-result]');
const dropZone = document.getElementById('drop-zone');

const copyText = async (text) => {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (_) {
    // Insecure-context fallback, NOT a legacy-browser one: navigator.clipboard
    // is undefined on plain http:// LAN IPs (it needs https or localhost) in
    // every current browser. Self-hosters serve over http, so keep this.
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.style.position = 'fixed';
    textarea.style.left = '-9999px';
    document.body.appendChild(textarea);
    textarea.focus();
    textarea.select();
    try {
      const ok = document.execCommand('copy');
      return ok;
    } catch (err) {
      return false;
    } finally {
      textarea.remove();
    }
  }
};

// Every value interpolated into an innerHTML template goes through this. The
// filename comes from the uploader's own ?name= parameter and is NOT escaped
// server-side (unlike the download page, which renders through a template that
// escapes automatically), so `?name=<img src=x onerror=...>` used to execute.
// Only the uploader can reach it, but it also meant any filename containing
// &, <, or " rendered wrong.
const escapeHtml = (value) =>
  String(value)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');

const setButtonState = (button, ok) => {
  const status = ok ? 'Copied!' : 'Copy failed';
  const original = button.dataset.label || button.textContent;
  button.dataset.label = original;
  button.textContent = status;
  // An aria-label outranks the text, so screen readers hear the status only
  // if it goes there too.
  const name = button.dataset.name || button.getAttribute('aria-label');
  if (name) {
    button.dataset.name = name;
    button.setAttribute('aria-label', status);
  }
  setTimeout(() => {
    button.textContent = original;
    if (name) {
      button.setAttribute('aria-label', name);
    }
  }, 1500);
};

// Renders the share URL as an SVG string via the vendored qrcode-generator
// (static/qr.js). Returns '' when the library failed to load.
const qrSvgTag = (text) => {
  if (typeof window.qrcode !== 'function' || !text) {
    return '';
  }
  try {
    const qr = window.qrcode(0, 'M'); // type 0 = auto-size to the data
    qr.addData(text);
    qr.make();
    return qr.createSvgTag({ cellSize: 4, margin: 0, scalable: true });
  } catch (_) {
    return '';
  }
};

// Download page: fill any [data-qr] placeholders with a QR of their URL
const qrHosts = document.querySelectorAll?.('[data-qr]') || [];
for (const el of qrHosts) {
  el.innerHTML = qrSvgTag(el.getAttribute('data-qr'));
}

const relativeTime = new Intl.RelativeTimeFormat('en', { numeric: 'auto' });
const TIME_UNITS = [['day', 86400], ['hour', 3600], ['minute', 60]];

// "5 minutes ago" for a time before `now`; a time after it (clock skew) is
// "just now", and an invalid date is null so the caller keeps its own text.
const relativeTimeText = (then, now) => {
  const seconds = (now - then) / 1000;
  if (Number.isNaN(seconds)) {
    return null;
  }
  const unit = TIME_UNITS.find(([, size]) => seconds >= size);
  if (!unit) {
    return 'just now';
  }
  const [name, size] = unit;
  return relativeTime.format(-Math.floor(seconds / size), name);
};

// Download page: the upload time arrives as UTC text; show it relative, with
// the local time on hover.
for (const time of document.querySelectorAll?.('time[datetime]') || []) {
  const uploaded = new Date(time.dateTime);
  const text = relativeTimeText(uploaded, Date.now());
  if (text) {
    time.title = uploaded.toLocaleString();
    time.textContent = text;
  }
}

// Download page text preview: Copy, the Wrap toggle, and Show all for text
// taller than the capped preview.
const textPreview = document.getElementById('file-contents');
if (textPreview) {
  const copyButton = document.querySelector('[data-copy-from="#file-contents"]');
  const wrapToggle = document.querySelector('[data-wrap-toggle]');
  const expandToggle = document.querySelector('[data-expand]');
  const showAllLabel = expandToggle.textContent;

  const syncExpandToggle = () => {
    const expanded = textPreview.classList.contains('expanded');
    expandToggle.hidden = !expanded && textPreview.scrollHeight <= textPreview.clientHeight;
  };

  wrapToggle.addEventListener('click', () => {
    const wrapped = !textPreview.classList.toggle('nowrap');
    wrapToggle.setAttribute('aria-pressed', String(wrapped));
    syncExpandToggle();
  });

  expandToggle.addEventListener('click', () => {
    const expanded = textPreview.classList.toggle('expanded');
    expandToggle.setAttribute('aria-expanded', String(expanded));
    expandToggle.textContent = expanded ? 'Show less' : showAllLabel;
    if (!expanded) {
      textPreview.closest('.content-block').scrollIntoView({ block: 'nearest' });
    }
  });

  copyButton.hidden = false;
  wrapToggle.hidden = false;
  syncExpandToggle();
  // Also re-measures when WebKit applies the stylesheet after this deferred
  // script has run, which left Show all hidden on a first visit.
  new ResizeObserver(syncExpandToggle).observe(textPreview);
}

// Clicking a readonly share link selects the whole value, so keyboard copy
// works without dragging across a long URL.
document.addEventListener('focusin', (event) => {
  const field = event.target;
  if (field?.matches?.('input[readonly]')) {
    field.select?.();
    // WebKit puts the caret where the focusing click is released, dropping
    // the selection
    field.addEventListener('mouseup', (up) => up.preventDefault(), { once: true });
  }
});

document.addEventListener('click', async (event) => {
  // data-copy carries the text directly; data-copy-from="#id" copies that
  // element's textContent (used for the inline file contents, so a large
  // body isn't duplicated into an attribute).
  const button = event.target.closest('[data-copy], [data-copy-from]');
  if (!button) {
    return;
  }
  let text = button.getAttribute('data-copy');
  if (text === null) {
    const target = document.querySelector(button.getAttribute('data-copy-from'));
    text = target ? target.textContent : '';
  }
  if (!text) {
    return;
  }
  const ok = await copyText(text);
  setButtonState(button, ok);
});

// Shares from the system Share menu, as sw.js stores them: one cache per
// share, named by the id the page gets as ?shared=<id>
const SHARE_CACHE_PREFIX = 'dksend-share-';
const SHARE_INDEX = '/share-target/index';
const SHARE_NOTICES = {
  failed: "Your browser couldn't keep what you shared, most likely because it is bigger than the storage the browser has free. Choose the file here instead.",
  unavailable: "The share didn't come through because sharing wasn't set up in this browser yet. Share again, or choose the file here.",
  textLeftOut: 'Only the files are uploaded: the text shared with them is left out.',
};

// Apps split a share across title, text and url differently, and Android
// repeats a page's link in text, so drop exact repeats and a link the text
// already holds.
const sharedText = ({ title, text, url }) => {
  const parts = [];
  for (const part of [title, text]) {
    const trimmed = (part || '').trim();
    if (trimmed && !parts.includes(trimmed)) {
      parts.push(trimmed);
    }
  }
  const link = (url || '').trim();
  if (link && !parts.some((part) => part.includes(link))) {
    parts.push(link);
  }
  return parts.join('\n');
};

// Reads the share stored under `id` and deletes it, so it fills the form
// only once. null when there is none.
const takeShare = async (cacheStorage, id) => {
  const cacheName = SHARE_CACHE_PREFIX + id;
  if (!(await cacheStorage.has(cacheName))) {
    return null;
  }
  const cache = await cacheStorage.open(cacheName);
  const indexResponse = await cache.match(SHARE_INDEX);
  if (!indexResponse) {
    return null;
  }
  const index = await indexResponse.json();
  const files = [];
  for (const { key, name, type } of index.files) {
    const blob = await (await cache.match(key)).blob();
    files.push(new File([blob], name, { type }));
  }
  await cacheStorage.delete(cacheName);
  return { files, text: sharedText(index) };
};

if (uploadForm) {
  const fileInput = document.getElementById('file');
  const filenameInput = document.getElementById('filename');
  const expirySelect = document.getElementById('expiry');
  const tokenInput = document.getElementById('token');
  const textInput = document.getElementById('text-input');
  const modeTabs = uploadForm.querySelectorAll?.('[data-mode-set]') || [];
  const oneLinkOption = document.getElementById('one-link-option');
  const oneLinkBox = document.getElementById('one-link');
  // Selected files as { file, name } pairs: paste assigns generated names,
  // everything else keeps the file's own name
  let selectedFiles = [];

  // File vs Text input mode. CSS shows/hides the drop zone and textarea
  // off the form's data-mode attribute (same pattern as data-auth-required).
  const setMode = (mode) => {
    uploadForm.dataset.mode = mode;
    for (const tab of modeTabs) {
      tab.setAttribute('aria-pressed', tab.getAttribute('data-mode-set') === mode ? 'true' : 'false');
    }
  };
  for (const tab of modeTabs) {
    tab.addEventListener('click', () => setMode(tab.getAttribute('data-mode-set')));
  }
  const dropLabel = dropZone?.querySelector('span');
  const DEFAULT_DROP_LABEL = dropLabel?.textContent || 'Drag & drop or click to choose a file';
  const DEFAULT_OVERRIDE_PLACEHOLDER = 'Leave blank to keep original';

  const setSelectedFiles = (entries) => {
    selectedFiles = entries;
    if (dropLabel) {
      if (entries.length === 0) {
        dropLabel.textContent = DEFAULT_DROP_LABEL;
      } else if (entries.length === 1) {
        dropLabel.textContent = entries[0].name || entries[0].file.name;
      } else {
        dropLabel.textContent = `${entries.length} files selected`;
      }
    }
    if (oneLinkOption) {
      oneLinkOption.hidden = entries.length < 2;
    }
    if (filenameInput) {
      // The override names exactly one file; disable it for batches
      if (entries.length > 1) {
        filenameInput.disabled = true;
        filenameInput.value = '';
        filenameInput.placeholder = 'Per-file names kept (multiple files)';
      } else {
        filenameInput.disabled = false;
        filenameInput.placeholder = DEFAULT_OVERRIDE_PLACEHOLDER;
      }
    }
  };

  const wrapFiles = (files) => Array.from(files || []).map((file) => ({ file, name: file.name }));

  const resetUploadForm = () => {
    uploadForm.reset();
    setSelectedFiles([]);
    setMode('file');
    if (result) {
      result.classList.add('hidden');
      result.innerHTML = '';
    }
    uploadForm.classList.remove('hidden');
  };

  document.addEventListener('click', (event) => {
    if (event.target.closest('[data-reset]')) {
      resetUploadForm();
    }
  });

  const setDragging = (active) => {
    if (dropZone) {
      dropZone.classList.toggle('dragging', active);
    }
  };

  ['dragenter', 'dragover'].forEach((eventName) => {
    dropZone?.addEventListener(eventName, (event) => {
      event.preventDefault();
      event.stopPropagation();
      setDragging(true);
    });
  });

  ['dragleave', 'dragend'].forEach((eventName) => {
    dropZone?.addEventListener(eventName, (event) => {
      event.preventDefault();
      event.stopPropagation();
      setDragging(false);
    });
  });

  dropZone?.addEventListener('drop', (event) => {
    event.preventDefault();
    event.stopPropagation();
    setDragging(false);
    const files = event.dataTransfer?.files;
    if (files && files.length) {
      setSelectedFiles(wrapFiles(files));
    }
  });

  ['dragenter', 'dragover', 'drop'].forEach((eventName) => {
    document.addEventListener(eventName, (event) => {
      event.preventDefault();
    });
  });

  fileInput?.addEventListener('change', () => {
    if (fileInput?.files?.length) {
      setSelectedFiles(wrapFiles(fileInput.files));
    }
  });

  const pastedFilename = (mime) => {
    const now = new Date();
    const pad = (value) => String(value).padStart(2, '0');
    const stamp = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
    const subtype = (mime || '').split('/')[1] || '';
    const ext = subtype.split('+')[0] || 'bin';
    return `pasted-${stamp}.${ext}`;
  };

  document.addEventListener('paste', (event) => {
    const files = event.clipboardData?.files;
    if (!files || !files.length) {
      // Text pastes (auth token, filename override) stay untouched
      return;
    }
    event.preventDefault();
    // Pasting a file while the form is in text mode used to select it and
    // update the (hidden) drop label, then submit ignored it and shared the
    // textarea instead — the paste silently did nothing. Switch modes so the
    // selection is the thing that actually gets uploaded.
    setMode('file');
    setSelectedFiles(
      Array.from(files).map((file) => ({ file, name: pastedFilename(file.type) })),
    );
  });

  // Install and Share-to: the worker (sw.js) makes the page installable and
  // catches shares from the system Share menu, which land here as ?shared=.
  // The sender still picks expiry and token and presses Upload.
  const showShareNotice = (message, tone = 'notice-danger') => {
    if (result) {
      result.innerHTML = `<p class="${tone}" role="alert">${escapeHtml(message)}</p>`;
      result.classList.remove('hidden');
    }
  };

  // status is a share's id, or why there is none: sw.js sends "failed", the
  // server "unavailable"
  const loadShare = async (status) => {
    if (status === 'unavailable') {
      showShareNotice(SHARE_NOTICES.unavailable);
      return;
    }
    const share = await takeShare(window.caches, status).catch(() => null);
    if (share?.files.length) {
      setMode('file');
      setSelectedFiles(wrapFiles(share.files));
      // A notice rather than an extra .txt: the sender picked files, and the
      // text is often a page title or link they never meant to send
      if (share.text) {
        showShareNotice(SHARE_NOTICES.textLeftOut, 'notice-warn');
      }
    } else if (share?.text && textInput) {
      setMode('text');
      textInput.value = share.text;
    } else {
      showShareNotice(SHARE_NOTICES.failed);
    }
  };

  navigator.serviceWorker?.register('/sw.js').catch(() => {});
  const shareStatus = new URLSearchParams(window.location?.search).get('shared');
  if (shareStatus) {
    window.history?.replaceState(null, '', '/');
    loadShare(shareStatus);
  }

  // Server injects its real limit via data-max-file-size; the constant is
  // only a fallback if the attribute is missing
  const MAX_FILE_SIZE = Number(uploadForm.dataset.maxFileSize) || 200 * 1024 * 1024;
  const submitButton = uploadForm.querySelector('button[type="submit"]');

  const humanSize = (bytes) => {
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let size = bytes;
    let idx = 0;
    while (size >= 1024 && idx < units.length - 1) {
      size /= 1024;
      idx += 1;
    }
    return idx === 0 ? `${bytes} ${units[idx]}` : `${size.toFixed(1)} ${units[idx]}`;
  };

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

  // XHR instead of fetch: only XMLHttpRequest exposes upload progress events.
  // fetch() upload progress (duplex streaming request bodies) is still
  // Chromium-only and HTTPS-only as of 2026, so XHR stays. Resolves with the
  // reply's JSON as { data }, on a 429 with { retryAfter } in milliseconds,
  // and with { dropped } when the connection fails.
  const sendOnce = (method, url, { body = null, headers = {}, onProgress } = {}) =>
    new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.open(method, url);
      for (const [name, value] of Object.entries(headers)) {
        xhr.setRequestHeader(name, value);
      }
      if (xhr.upload && onProgress) {
        xhr.upload.onprogress = (event) => {
          if (event.lengthComputable) {
            onProgress(event.loaded, event.total);
          }
        };
      }
      xhr.onload = () => {
        if (xhr.status === 429) {
          // Whole seconds; a reply without one waits a second
          const seconds = Number(xhr.getResponseHeader?.('Retry-After')) || 1;
          resolve({ retryAfter: Math.max(1, seconds) * 1000 });
          return;
        }
        let data;
        try {
          data = JSON.parse(xhr.responseText);
        } catch (_) {
          reject(new Error('Unexpected server response'));
          return;
        }
        if (data.success) {
          resolve({ data });
        } else {
          reject(new Error(data.error?.message || 'Upload failed'));
        }
      };
      xhr.onerror = () => resolve({ dropped: true });
      xhr.send(body);
    });

  // A rate-limited request waits out the server's Retry-After and goes again,
  // so a big batch slows to the server's pace instead of losing its last
  // files. A dropped connection goes again after 1, 2, then 4 seconds.
  const RETRIES = { refused: 9, dropped: 3 };
  const GIVE_UP = {
    refused: 'Too many requests. Try again shortly.',
    dropped: 'Network error during upload',
  };
  const request = async (method, url, options) => {
    const failures = { refused: 0, dropped: 0 };
    for (;;) {
      const { data, retryAfter, dropped } = await sendOnce(method, url, options);
      if (data) {
        return data;
      }
      const reason = dropped ? 'dropped' : 'refused';
      failures[reason] += 1;
      if (failures[reason] > RETRIES[reason]) {
        throw new Error(GIVE_UP[reason]);
      }
      const wait = dropped ? 1000 * 2 ** (failures.dropped - 1) : retryAfter;
      options.onWait?.(wait, reason);
      await sleep(wait);
    }
  };

  // X-Upload-Token instead of Authorization: reverse proxies with auth
  // middleware intercept Authorization and reject the request with their own
  // non-JSON error page
  const tokenHeaders = (token) => (token ? { 'X-Upload-Token': token } : {});

  const uploadFile = (file, { name, expires, token, collection, onProgress, onWait }) => {
    const params = new URLSearchParams();
    if (name) {
      params.set('name', name);
    }
    const headers = tokenHeaders(token);
    if (collection) {
      // A file in a collection expires with it, so it sends no expiry
      params.set('collection', collection.code);
      headers['X-Collection-Token'] = collection.delete_token;
    } else if (expires) {
      params.set('expires', expires);
    }
    return request('PUT', '/?' + params.toString(), { body: file, headers, onProgress, onWait });
  };

  const createCollection = ({ expires, token, onWait }) => {
    const query = expires ? '?' + new URLSearchParams({ expires }).toString() : '';
    return request('POST', '/collections' + query, { headers: tokenHeaders(token), onWait });
  };

  const renderProgressHtml = (label, loaded, total) => {
    const pct = total ? Math.floor((loaded / total) * 100) : 0;
    return `
      <div class="upload-progress" role="status" aria-live="polite">
        <p>Uploading <strong>${escapeHtml(label)}</strong>…</p>
        <progress max="${total}" value="${loaded}"></progress>
        <span class="progress-text">${pct}% · ${humanSize(loaded)} / ${humanSize(total)}</span>
      </div>
    `;
  };

  const WAIT_REASONS = { refused: 'It asked for a pause.', dropped: 'The connection dropped.' };
  const renderWaitingHtml = (label, ms, reason) => `
      <div class="upload-progress" role="status" aria-live="polite">
        <p>Waiting for the server…</p>
        <span class="progress-text">${WAIT_REASONS[reason]} Retrying ${escapeHtml(label)} in ${Math.round(ms / 1000)} s.</span>
      </div>
    `;

  const renderResultCard = (data) => {
    // The server-side expiry clamp is an adjustment, not a failure.
    const warning = data.warning ? `<p class="notice-warn">${escapeHtml(data.warning)}</p>` : '';
    const hashRow = data.sha256
      ? `<div class="link-row hash-row"><span class="row-label">SHA-256</span><input type="text" readonly aria-label="SHA-256" value="${escapeHtml(data.sha256)}"><button type="button" class="btn btn-secondary" data-copy="${escapeHtml(data.sha256)}">Copy</button></div>`
      : '';
    const deleteRow = data.delete_url
      ? `<div class="link-row"><span class="row-label">Delete</span><input type="text" readonly aria-label="Delete link" value="${escapeHtml(data.delete_url)}"><button type="button" class="btn btn-secondary" data-copy="${escapeHtml(data.delete_url)}">Copy</button></div>`
      : '';
    return `
      <div class="file-card">
        <p><strong>${escapeHtml(data.filename)}</strong> (${Math.round(data.size_bytes / 1024)} KB)</p>
        ${warning}
        <div class="result-actions">
          <a class="btn btn-secondary" href="${escapeHtml(data.download_page_url)}" target="_blank" rel="noopener">Open download page</a>
        </div>
        <div class="qr-block" role="img" aria-label="QR code for this share link">${qrSvgTag(data.download_page_url)}</div>
        <div class="link-list">
          <div class="link-row">
            <span class="row-label">Page</span>
            <input type="text" readonly aria-label="Page link" value="${escapeHtml(data.download_page_url)}">
            <button type="button" class="btn btn-secondary" data-copy="${escapeHtml(data.download_page_url)}">Copy</button>
          </div>
          <div class="link-row">
            <span class="row-label">Raw</span>
            <input type="text" readonly aria-label="Raw link" value="${escapeHtml(data.raw_download_url)}">
            <button type="button" class="btn btn-secondary" data-copy="${escapeHtml(data.raw_download_url)}">Copy</button>
          </div>
          ${hashRow}
          ${deleteRow}
        </div>
      </div>
    `;
  };

  const renderErrorCard = (name, message) => `
    <div class="file-card file-card-error">
      <p><strong>${escapeHtml(name)}</strong></p>
      <p class="notice-danger">${escapeHtml(message)}</p>
    </div>
  `;

  const filesLabel = (count) => (count === 1 ? '1 file' : `${count} files`);

  const renderFileResult = ({ name, data, error }) =>
    error
      ? `<li><strong>${escapeHtml(name)}</strong> <span class="notice-danger">${escapeHtml(error)}</span></li>`
      : `<li><a href="${escapeHtml(data.download_page_url)}" target="_blank" rel="noopener">${escapeHtml(data.filename)}</a> <span class="file-size">${humanSize(data.size_bytes)}</span> <a class="file-delete" href="${escapeHtml(data.delete_url)}" target="_blank" rel="noopener" aria-label="Delete ${escapeHtml(data.filename)}">Delete</a></li>`;

  // One card for the batch: the collection's link, its QR and Delete all, and
  // folded under them each file's result, failures first
  const renderCollectionCard = (collection, results) => {
    const failed = results.filter((outcome) => outcome.error);
    const uploaded = results.filter((outcome) => outcome.data);
    const total = uploaded.reduce((sum, { data }) => sum + data.size_bytes, 0);
    const warning = collection.warning ? `<p class="notice-warn">${escapeHtml(collection.warning)}</p>` : '';
    const failures = failed.length ? ` · <span class="notice-danger">${failed.length} failed</span>` : '';
    return `
      <div class="file-card">
        <p><strong>${filesLabel(uploaded.length)}</strong> (${humanSize(total)}), one link</p>
        ${warning}
        <div class="result-actions">
          <a class="btn btn-secondary" href="${escapeHtml(collection.page_url)}" target="_blank" rel="noopener">Open collection page</a>
        </div>
        <div class="qr-block" role="img" aria-label="QR code for this share link">${qrSvgTag(collection.page_url)}</div>
        <div class="link-list">
          <div class="link-row">
            <span class="row-label">Page</span>
            <input type="text" readonly aria-label="Page link" value="${escapeHtml(collection.page_url)}">
            <button type="button" class="btn btn-secondary" data-copy="${escapeHtml(collection.page_url)}">Copy</button>
          </div>
          <div class="link-row">
            <span class="row-label">Delete all</span>
            <input type="text" readonly aria-label="Delete all link" value="${escapeHtml(collection.delete_url)}">
            <button type="button" class="btn btn-secondary" data-copy="${escapeHtml(collection.delete_url)}">Copy</button>
          </div>
        </div>
        <p class="result-note">Anyone with the Delete all link can delete every file here.</p>
        <details class="file-results">
          <summary>${filesLabel(results.length)}${failures}</summary>
          <ul>${[...failed, ...uploaded].map(renderFileResult).join('')}</ul>
        </details>
      </div>
    `;
  };

  // Exactly one h3 and one reset button regardless of file count
  const renderSummaryHtml = () => `
    <h3>Uploaded</h3>
    <div class="result-actions">
      <button type="button" class="btn btn-secondary" data-reset>Upload another file</button>
    </div>
  `;

  const showResult = (html) => {
    if (result) {
      result.innerHTML = html;
    }
  };

  // Uploads one file while `show` draws its progress, or its wait when the
  // server is rate limiting. Never throws: returns { name, data } or { name, error }.
  const uploadOne = async ({ file, name, label }, options, show) => {
    if (file.size > MAX_FILE_SIZE) {
      return { name, error: `File is too large (${humanSize(file.size)}). Maximum size is ${humanSize(MAX_FILE_SIZE)}.` };
    }
    show(renderProgressHtml(label, 0, file.size));
    // Rewriting result.innerHTML re-parses every already-finished card,
    // rebuilding their QR <svg>s and inputs and dropping any selection the
    // user had in them. xhr fires progress far more often than the display
    // changes, so only redraw when the percentage the user sees actually
    // moves: for a large upload that is at most 101 redraws instead of one
    // per network chunk.
    let lastPct = -1;
    try {
      const data = await uploadFile(file, {
        ...options,
        name,
        onProgress: (loaded, total) => {
          const pct = total ? Math.floor((loaded / total) * 100) : 0;
          if (pct === lastPct) {
            return;
          }
          lastPct = pct;
          show(renderProgressHtml(label, loaded, total));
        },
        onWait: (ms, reason) => {
          lastPct = -1;
          show(renderWaitingHtml(label, ms, reason));
        },
      });
      return { name, data };
    } catch (err) {
      return { name, error: err.message };
    }
  };

  // One card per file, each drawn as soon as its file finishes
  const uploadSeparately = async (items, options) => {
    let cardsHtml = '';
    let uploaded = 0;
    for (const item of items) {
      const outcome = await uploadOne(item, options, (progress) => showResult(progress + cardsHtml));
      // One failed file must not abort the rest of the batch
      cardsHtml += outcome.data ? renderResultCard(outcome.data) : renderErrorCard(outcome.name, outcome.error);
      uploaded += outcome.data ? 1 : 0;
      showResult(cardsHtml);
    }
    showResult((uploaded > 0 ? renderSummaryHtml() : '') + cardsHtml);
    return uploaded > 0;
  };

  // A collection first, then each file into it, then one card for them all
  const uploadAsCollection = async (items, options) => {
    let collection;
    try {
      collection = await createCollection({
        ...options,
        onWait: (ms, reason) => showResult(renderWaitingHtml('the link', ms, reason)),
      });
    } catch (err) {
      showResult(renderErrorCard('One link for all files', err.message));
      return false;
    }
    const results = [];
    for (const item of items) {
      results.push(await uploadOne(item, { ...options, collection }, showResult));
    }
    if (!results.some((outcome) => outcome.data)) {
      showResult(results.map((outcome) => renderErrorCard(outcome.name, outcome.error)).join(''));
      return false;
    }
    showResult(renderSummaryHtml() + renderCollectionCard(collection, results));
    return true;
  };

  uploadForm.addEventListener('submit', async (event) => {
    event.preventDefault();
    const override = (filenameInput?.value || '').trim();

    let entries;
    if (uploadForm.dataset.mode === 'text') {
      // Text mode: wrap the textarea as a text/plain blob and reuse the file
      // path. uploadFile only reads .size and sends the body (the name rides
      // the ?name= param), so a Blob is enough — no File global needed.
      const text = textInput?.value || '';
      if (!text.trim()) {
        return;
      }
      const blob = new Blob([text], { type: 'text/plain' });
      entries = [{ file: blob, name: override || 'note.txt' }];
    } else {
      entries = selectedFiles.length ? selectedFiles : wrapFiles(fileInput?.files);
    }
    if (!entries.length) {
      return;
    }

    const items = entries.map(({ file, name }, index) => {
      // The override only ever applies to a single selected file
      const fileName = entries.length === 1 && override ? override : name || file.name;
      const label = entries.length > 1 ? `${fileName} (file ${index + 1} of ${entries.length})` : fileName;
      return { file, name: fileName, label };
    });
    const options = { expires: expirySelect?.value || '', token: (tokenInput?.value || '').trim() };

    if (result) {
      result.classList.remove('hidden');
    }
    if (submitButton) {
      submitButton.disabled = true;
      submitButton.textContent = 'Uploading...';
    }

    const oneLink = items.length > 1 && oneLinkBox?.checked;
    const succeeded = await (oneLink ? uploadAsCollection(items, options) : uploadSeparately(items, options));
    if (succeeded) {
      uploadForm.classList.add('hidden');
      result?.scrollIntoView?.({ block: 'nearest' });
    }
    if (submitButton) {
      submitButton.disabled = false;
      submitButton.textContent = 'Upload';
    }
  });
}
