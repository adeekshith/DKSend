import { test, expect, Page } from '@playwright/test';
import { createHash, randomBytes } from 'crypto';
import { closeSync, ftruncateSync, mkdtempSync, openSync, writeFileSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';

const ORIGIN = 'http://localhost:3000';
const DEFAULT_LABEL = 'Drag & drop or click to choose a file';

type FilePayload = { name: string; mimeType: string; buffer: Buffer };
type Share = { files?: string[] | FilePayload[]; title?: string; text?: string; url?: string };

// What Chrome does with the manifest's share_target: a multipart form POST
// to /share, files under "files" and the text parts under their own names
async function shareFromMenu(page: Page, { files = [], ...fields }: Share) {
  await page.evaluate((fields) => {
    const form = document.createElement('form');
    form.id = 'share-menu';
    form.method = 'post';
    form.action = '/share';
    form.enctype = 'multipart/form-data';
    form.hidden = true;
    const input = document.createElement('input');
    input.type = 'file';
    input.name = 'files';
    input.multiple = true;
    form.append(input);
    for (const [name, value] of Object.entries(fields)) {
      const field = document.createElement('input');
      field.name = name;
      field.value = value as string;
      form.append(field);
    }
    document.body.append(form);
  }, fields);
  if (files.length) {
    await page.locator('#share-menu input[type=file]').setInputFiles(files);
  }
  await page.locator('#share-menu').evaluate((form: HTMLFormElement) => form.submit());
}

async function openWithWorker(page: Page) {
  await page.goto('/');
  await page.waitForFunction(() => navigator.serviceWorker.controller !== null);
}

function tempFile(name: string, contents: string | Buffer) {
  const path = join(mkdtempSync(join(tmpdir(), 'share-')), name);
  writeFileSync(path, contents);
  return path;
}

// All zeros and sparse, so no memory or disk goes on its size
function sparseFile(name: string, size: number) {
  const path = join(mkdtempSync(join(tmpdir(), 'share-')), name);
  const fd = openSync(path, 'w');
  ftruncateSync(fd, size);
  closeSync(fd);
  return path;
}

const storedShares = (page: Page) =>
  page.evaluate(async () => (await caches.keys()).filter((name) => name.startsWith('dksend-share')));

async function rawBodies(page: Page) {
  const values = await page.locator('[data-result] .link-row input').evaluateAll((inputs) =>
    inputs.map((input) => (input as HTMLInputElement).value),
  );
  const bodies = [];
  for (const url of values.filter((value) => value.includes('/raw/'))) {
    bodies.push(await (await page.request.get(url)).text());
  }
  return bodies.sort();
}

// The bodies of the files in the result's collection, through its page link
async function collectionBodies(page: Page) {
  const pageUrl = await page.locator('[data-result] .link-row input').first().inputValue();
  const collection = await (await page.request.get(pageUrl, { headers: { Accept: 'application/json' } })).json();
  const bodies = [];
  for (const file of collection.files) {
    bodies.push(await (await page.request.get(file.raw_download_url)).text());
  }
  return bodies.sort();
}

test.describe('the installed app', () => {
  test('the worker registers at the root and controls the page', async ({ page }) => {
    await openWithWorker(page);
    const worker = await page.evaluate(async () => {
      const registration = await navigator.serviceWorker.ready;
      return { script: navigator.serviceWorker.controller!.scriptURL, scope: registration.scope };
    });
    expect(worker).toEqual({ script: `${ORIGIN}/sw.js`, scope: `${ORIGIN}/` });
  });

  test('the manifest is served as one and its icons load at their stated sizes', async ({ page }) => {
    await page.goto('/');
    const href = await page.locator('link[rel="manifest"]').getAttribute('href');
    const response = await page.request.get(href!);
    expect(response.headers()['content-type']).toBe('application/manifest+json');
    const manifest = await response.json();
    expect(manifest.icons.length).toBeGreaterThanOrEqual(3);

    for (const icon of manifest.icons) {
      const size = await page.evaluate(async (src) => {
        const image = new Image();
        image.src = src;
        await image.decode();
        return `${image.naturalWidth}x${image.naturalHeight}`;
      }, icon.src);
      expect(size, icon.src).toBe(icon.sizes);
    }
    const touchIcon = await page.locator('link[rel="apple-touch-icon"]').getAttribute('href');
    expect((await page.request.get(touchIcon!)).status()).toBe(200);
  });

  test('opening /share directly lands on the upload page', async ({ page }) => {
    await page.goto('/share');
    await expect(page).toHaveURL(`${ORIGIN}/`);
    await expect(page.locator('#upload-form')).toBeVisible();
  });
});

test.describe('a share from the Share menu', () => {
  test.skip(({ browserName }) => browserName !== 'chromium', 'Only Chromium has share_target');

  test('two shared files land preselected, the URL cleaned, and upload', async ({ page }) => {
    const first = tempFile('IMG_0001.jpg', 'first shared photo');
    const second = tempFile('IMG_0002.jpg', 'second shared photo');
    await openWithWorker(page);

    await shareFromMenu(page, { files: [first, second] });
    await expect(page.locator('#drop-zone span')).toHaveText('2 files selected');
    await expect(page).toHaveURL(`${ORIGIN}/`);
    await expect(page.locator('#upload-form')).toHaveAttribute('data-mode', 'file');
    await expect(page.locator('#filename')).toBeDisabled();
    // Nothing goes up until the sender presses Upload
    await expect(page.locator('[data-result]')).toBeHidden();

    await expect(page.locator('#one-link-option')).toBeVisible();
    await expect(page.locator('#one-link')).toBeChecked();

    await page.locator('#expiry').selectOption({ index: 1 });
    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    // Two shared photos are one collection, under one link
    await expect(page.locator('[data-result] .file-card')).toHaveCount(1);
    await expect(page.locator('[data-result] .file-results li')).toHaveText([/^IMG_0001\.jpg /, /^IMG_0002\.jpg /]);
    expect(await collectionBodies(page)).toEqual(['first shared photo', 'second shared photo']);
  });

  test('a shared link and its text land in Text mode', async ({ page }) => {
    await openWithWorker(page);

    await shareFromMenu(page, { title: 'Example', text: 'Have a look', url: 'https://example.com/a' });
    await expect(page.locator('#upload-form')).toHaveAttribute('data-mode', 'text');
    await expect(page.locator('#text-input')).toHaveValue('Example\nHave a look\nhttps://example.com/a');
    await expect(page).toHaveURL(`${ORIGIN}/`);

    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    expect(await rawBodies(page)).toEqual(['Example\nHave a look\nhttps://example.com/a']);
  });

  test('files shared with text are selected, with a note that the text is left out', async ({ page }) => {
    await openWithWorker(page);
    await shareFromMenu(page, { files: [tempFile('screenshot.png', 'png bytes')], text: 'https://example.com/a' });
    await expect(page.locator('#drop-zone span')).toHaveText('screenshot.png');
    await expect(page.locator('[data-result] [role="alert"]')).toContainText('the text shared with them is left out');
  });

  test('several files shared with text go up under one link, without the text', async ({ page }) => {
    await openWithWorker(page);
    await shareFromMenu(page, {
      files: [tempFile('IMG_0003.jpg', 'third shared photo'), tempFile('IMG_0004.jpg', 'fourth shared photo')],
      title: 'Holiday',
      text: 'https://example.com/album',
    });
    await expect(page.locator('#drop-zone span')).toHaveText('2 files selected');
    await expect(page.locator('[data-result] [role="alert"]')).toContainText('the text shared with them is left out');
    await expect(page.locator('#one-link')).toBeChecked();

    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    await expect(page.locator('[data-result] .file-card')).toHaveCount(1);
    expect(await collectionBodies(page)).toEqual(['fourth shared photo', 'third shared photo']);
  });

  test('a quote in a shared file name survives Chromium escaping it', async ({ page }) => {
    await openWithWorker(page);
    await shareFromMenu(page, { files: [{ name: 'say "hi".txt', mimeType: 'text/plain', buffer: Buffer.from('hi') }] });
    await expect(page.locator('#drop-zone span')).toHaveText('say "hi".txt');

    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] .file-card strong')).toHaveText('say "hi".txt');
  });

  test('two shares at once each land in their own tab', async ({ context }) => {
    const [first, second] = [await context.newPage(), await context.newPage()];
    await openWithWorker(first);
    await openWithWorker(second);
    // Hold the first tab's script, so its share is still waiting when the
    // second one is stored and taken
    let release!: () => void;
    const released = new Promise<void>((resolve) => (release = resolve));
    let reached!: () => void;
    const held = new Promise<void>((resolve) => (reached = resolve));
    await first.route('**/static/app.js*', async (route) => {
      reached();
      await released;
      await route.continue();
    });

    await shareFromMenu(first, { files: [tempFile('first-a.txt', 'first tab, a'), tempFile('first-b.txt', 'first tab, b')] });
    await held;
    await shareFromMenu(second, { files: [tempFile('second.txt', 'from the second tab')] });
    await expect(second.locator('#drop-zone span')).toHaveText('second.txt');
    release();
    await expect(first.locator('#drop-zone span')).toHaveText('2 files selected');
    expect(await storedShares(first)).toEqual([]);

    // Each tab uploads exactly what was shared to it
    await first.click('button[type="submit"]');
    await expect(first.locator('[data-result] h3')).toHaveText('Uploaded');
    expect(await collectionBodies(first)).toEqual(['first tab, a', 'first tab, b']);
    await second.click('button[type="submit"]');
    await expect(second.locator('[data-result] h3')).toHaveText('Uploaded');
    expect(await rawBodies(second)).toEqual(['from the second tab']);
  });

  test('the stored share is cleared once loaded, so a reload starts empty', async ({ page }) => {
    await openWithWorker(page);
    await shareFromMenu(page, { files: [tempFile('notes.txt', 'shared once')] });
    await expect(page.locator('#drop-zone span')).toHaveText('notes.txt');
    expect(await storedShares(page)).toEqual([]);

    await page.reload();
    await page.waitForFunction(() => document.readyState === 'complete');
    await expect(page.locator('#drop-zone span')).toHaveText(DEFAULT_LABEL);
    await expect(page.locator('[data-result]')).toBeHidden();
  });

  test('a 20 MB share keeps every byte on its way through the worker', async ({ page }) => {
    const bytes = randomBytes(20 * 1024 * 1024);
    const sha256 = createHash('sha256').update(bytes).digest('hex');
    await openWithWorker(page);

    await shareFromMenu(page, { files: [tempFile('clip.mp4', bytes)] });
    await expect(page.locator('#drop-zone span')).toHaveText('clip.mp4');
    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded', { timeout: 20_000 });
    await expect(page.locator('[data-result] .hash-row input')).toHaveValue(sha256);
  });

  test('a share bigger than the storage left says so and selects nothing', async ({ page }) => {
    await openWithWorker(page);
    const cdp = await page.context().newCDPSession(page);
    await cdp.send('Storage.overrideQuotaForOrigin', { origin: ORIGIN, quotaSize: 1024 * 1024 });

    await shareFromMenu(page, { files: [tempFile('big.mov', randomBytes(3 * 1024 * 1024))] });
    await expect(page.locator('[data-result] [role="alert"]')).toContainText('bigger than the storage');
    await expect(page).toHaveURL(`${ORIGIN}/`);
    await expect(page.locator('#drop-zone span')).toHaveText(DEFAULT_LABEL);
    expect(await storedShares(page)).toEqual([]);
  });
});

test.describe('with service workers blocked', () => {
  test.use({ serviceWorkers: 'block' });

  test('the upload page works exactly as before', async ({ page }) => {
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    await page.goto('/');
    await page.waitForFunction(() => document.readyState === 'complete');
    expect(await page.evaluate(() => navigator.serviceWorker?.controller ?? null)).toBeNull();

    await page.locator('#file').setInputFiles(tempFile('plain.txt', 'no worker here'));
    await expect(page.locator('#drop-zone span')).toHaveText('plain.txt');
    await page.click('button[type="submit"]');
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    expect(await rawBodies(page)).toEqual(['no worker here']);
    expect(errors).toEqual([]);
  });

  // 5 MB, so the browser is still sending when the server answers
  test('a share the server gets lands on the upload page with a notice', async ({ page }) => {
    await page.goto('/');
    await shareFromMenu(page, { files: [tempFile('lost.jpg', randomBytes(5 * 1024 * 1024))] });
    await expect(page.locator('[data-result] [role="alert"]')).toContainText('Share again');
    await expect(page).toHaveURL(`${ORIGIN}/`);
    await expect(page.locator('#drop-zone span')).toHaveText(DEFAULT_LABEL);
  });

  test('a share over the upload limit still lands on the notice', async ({ page }) => {
    test.slow();
    await page.goto('/');
    const limit = Number(await page.locator('#upload-form').getAttribute('data-max-file-size'));
    await shareFromMenu(page, { files: [sparseFile('long-video.mp4', limit + 16 * 1024 * 1024)] });
    await expect(page.locator('[data-result] [role="alert"]')).toContainText('Share again', { timeout: 60_000 });
    await expect(page).toHaveURL(`${ORIGIN}/`);
  });
});
