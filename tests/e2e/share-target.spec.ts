import { test, expect, Page } from '@playwright/test';
import { createHash, randomBytes } from 'crypto';
import { writeFileSync, mkdtempSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';

const ORIGIN = 'http://localhost:3000';
const DEFAULT_LABEL = 'Drag & drop or click to choose a file';

type Share = { files?: string[]; title?: string; text?: string; url?: string };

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

const storedShare = (page: Page) => page.evaluate(() => caches.has('dksend-share'));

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

test.describe('installed app and Share-to', () => {
  test('the worker registers at the root and controls the page', async ({ page }) => {
    await openWithWorker(page);
    const worker = await page.evaluate(async () => {
      const registration = await navigator.serviceWorker.ready;
      return { script: navigator.serviceWorker.controller!.scriptURL, scope: registration.scope };
    });
    expect(worker).toEqual({ script: `${ORIGIN}/sw.js`, scope: `${ORIGIN}/` });
  });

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

  test('the stored share is cleared once loaded, so a reload starts empty', async ({ page }) => {
    await openWithWorker(page);
    await shareFromMenu(page, { files: [tempFile('notes.txt', 'shared once')] });
    await expect(page.locator('#drop-zone span')).toHaveText('notes.txt');
    expect(await storedShare(page)).toBe(false);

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
    expect(await storedShare(page)).toBe(false);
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
});
