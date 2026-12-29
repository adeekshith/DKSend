import { test, expect, Locator, Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const fixture = (file: string) => readFileSync(join(__dirname, 'fixtures', 'media', file));

// The 20-byte start of a 64-bit Linux executable
const ELF = Buffer.from('7f454c4602010100000000000000000003003e00', 'hex');
const HTML = '<!doctype html><script>alert(document.domain)</script><p>hello</p>';

// Shares through the API and returns the download page URL and the URL the
// page shows the file from.
async function share(page: Page, name: string, body: string | Buffer) {
  const response = await page.request.put(`/?name=${encodeURIComponent(name)}`, { data: body });
  expect(response.status()).toBe(201);
  const { code, download_page_url: pageUrl } = await response.json();
  return { pageUrl, inlineUrl: `/raw/${code}/${encodeURIComponent(name)}?inline=1` };
}

async function open(page: Page, name: string, body: string | Buffer) {
  const shared = await share(page, name, body);
  await page.goto(shared.pageUrl);
  return shared.inlineUrl;
}

const metaLine = (page: Page) => page.locator('.file-meta p').first();
const warning = (page: Page) => page.locator('.file-meta .notice-warn');
const shareSection = (page: Page) => page.locator('details.share');
const loadedWidth = (img: Locator) => img.evaluate((el: HTMLImageElement) => (el.complete ? el.naturalWidth : 0));
const metadata = (player: Locator) =>
  player.evaluate((el: HTMLMediaElement) => ({ ready: el.readyState, duration: el.duration, error: el.error?.code ?? null }));

const IMAGES = [
  ['clip.png', 'PNG image'],
  ['clip.jpg', 'JPEG image'],
  ['clip.gif', 'GIF image'],
  ['clip.webp', 'WebP image'],
  ['clip.avif', 'AVIF image'],
];

// Linux WebKit's GStreamer backend may read no duration from these streams
const NO_DURATION_IN_LINUX_WEBKIT = ['clip.aac', 'clip.ogg'];

const PLAYERS = [
  ['clip.mp4', 'video', 'MP4 video'],
  ['clip.webm', 'video', 'WebM video'],
  ['clip.mp3', 'audio', 'MP3 audio'],
  ['clip.m4a', 'audio', 'M4A audio'],
  ['clip.aac', 'audio', 'AAC audio'],
  ['clip.opus', 'audio', 'Ogg audio'],
  ['clip.ogg', 'audio', 'Ogg audio'],
  ['clip.wav', 'audio', 'WAV audio'],
  ['clip.flac', 'audio', 'FLAC audio'],
];

for (const [file, kind] of IMAGES) {
  test(`${kind}: the preview loads and names the kind beside the size`, async ({ page }) => {
    const inlineUrl = await open(page, file, fixture(file));
    const img = page.locator('.media-preview img');
    await expect(img).toHaveAttribute('src', inlineUrl);
    await expect(img).toHaveAttribute('alt', file);
    await expect.poll(() => loadedWidth(img)).toBeGreaterThan(0);
    await expect(metaLine(page)).toHaveText(new RegExp(`^${kind}\\s·\\s[\\d.]+ K?B\\s·\\suploaded `));
    await expect(warning(page)).toHaveCount(0);
  });
}

test('clicking the image opens it full size in a new tab', async ({ page }) => {
  const inlineUrl = await open(page, 'clip.png', fixture('clip.png'));
  const [tab] = await Promise.all([page.waitForEvent('popup'), page.locator('.media-preview a').click()]);
  await tab.waitForLoadState();
  expect(new URL(tab.url()).pathname + new URL(tab.url()).search).toBe(inlineUrl);
  await expect.poll(() => loadedWidth(tab.locator('img'))).toBe(96);
});

test('an image is scaled to fit, no wider than the card and no taller than the text preview', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await open(page, 'wide.png', fixture('wide.png'));
  const block = (await page.locator('.media-preview').boundingBox())!;
  const wide = (await page.locator('.media-preview img').boundingBox())!;
  expect(wide.width).toBeGreaterThan(0);
  expect(wide.x + wide.width).toBeLessThanOrEqual(block.x + block.width);

  await open(page, 'tall.png', fixture('tall.png'));
  const tall = (await page.locator('.media-preview img').boundingBox())!;
  expect(tall.height).toBeGreaterThan(0);
  expect(tall.height).toBeLessThanOrEqual(800 * 0.6 + 0.5);
  expect(tall.width / tall.height, 'the aspect ratio is kept').toBeCloseTo(120 / 2400, 2);
});

for (const [file, tag, kind] of PLAYERS) {
  test(`${kind} (${file}): a <${tag}> on the inline URL loads its metadata`, async ({ page, browserName }) => {
    const inlineUrl = await open(page, file, fixture(file));
    const player = page.locator(`.media-preview ${tag}`);
    await expect(player).toHaveAttribute('src', inlineUrl);
    await expect(player).toHaveAttribute('controls', '');
    await expect(player).toHaveAttribute('preload', 'metadata');
    await expect.poll(async () => (await metadata(player)).ready).toBeGreaterThanOrEqual(1);
    const { duration, error } = await metadata(player);
    expect(error).toBeNull();
    if (!(browserName === 'webkit' && NO_DURATION_IN_LINUX_WEBKIT.includes(file))) expect(duration).toBeGreaterThan(0);
    await expect(metaLine(page)).toHaveText(new RegExp(`^${kind}\\s·\\s`));
  });
}

test('a PDF gets Open in browser beside Download, and no embedded viewer', async ({ page }) => {
  const inlineUrl = await open(page, 'doc.pdf', fixture('doc.pdf'));
  const actions = page.locator('.file-head .actions').getByRole('link');
  await expect(actions).toHaveText(['Download', 'Open in browser']);
  const openLink = page.getByRole('link', { name: 'Open in browser' });
  await expect(openLink).toHaveAttribute('href', inlineUrl);
  await expect(openLink).toHaveAttribute('target', '_blank');
  await expect(page.locator('iframe, embed, object, .media-preview')).toHaveCount(0);
  await expect(metaLine(page)).toHaveText(/^PDF document\s·\s/);

  const served = await page.request.get(inlineUrl);
  expect(served.headers()['content-type']).toBe('application/pdf');
  expect(served.headers()['content-disposition']).toMatch(/^inline; filename="doc.pdf"/);
});

// The headless shell has no PDF viewer; full Chromium does, and shows the PDF
// under the same sandboxing policy as every other inline type.
test('Open in browser shows the PDF in a new tab, in Chromium with its PDF viewer', async ({ playwright, browserName }) => {
  test.skip(browserName !== 'chromium', "it drives Chromium's own viewer, so the Chromium projects run it");
  const browser = await playwright.chromium.launch({ channel: 'chromium' });
  try {
    const context = await browser.newContext({ baseURL: test.info().project.use.baseURL });
    const page = await context.newPage();
    const inlineUrl = await open(page, 'doc.pdf', fixture('doc.pdf'));
    const [tab] = await Promise.all([
      page.waitForEvent('popup'),
      page.getByRole('link', { name: 'Open in browser' }).click(),
    ]);
    await expect.poll(() => new URL(tab.url()).pathname + new URL(tab.url()).search).toBe(inlineUrl);
    const viewer = () => tab.frames().find((frame) => frame.url().startsWith('chrome-extension://'));
    await expect.poll(() => Boolean(viewer())).toBe(true);
    const pageCount = () =>
      viewer()!.evaluate(() => {
        const toolbar = document.querySelector('pdf-viewer')?.shadowRoot?.querySelector('viewer-toolbar');
        const selector = toolbar?.shadowRoot?.querySelector('viewer-page-selector');
        return selector?.shadowRoot?.textContent?.replace(/\s+/g, '') ?? '';
      });
    await expect.poll(pageCount, 'the viewer opened the one-page document').toBe('/1');
  } finally {
    await browser.close();
  }
});

test('an image over 25 MB is linked like a PDF, and the page never fetches it', async ({ page }) => {
  const png = fixture('clip.png');
  const overCap = Buffer.concat([png, Buffer.alloc(25 * 1024 * 1024 + 1 - png.length)]);
  const { pageUrl, inlineUrl } = await share(page, 'scan.png', overCap);
  const fetched: string[] = [];
  page.on('request', (request) => {
    if (new URL(request.url()).pathname.startsWith('/raw/')) fetched.push(request.url());
  });
  await page.goto(pageUrl);
  await page.waitForLoadState('networkidle');
  expect(fetched, 'no request for the image').toEqual([]);
  await expect(page.locator('img, .media-preview')).toHaveCount(0);
  await expect(page.locator('.file-head .actions').getByRole('link')).toHaveText(['Download', 'Open in browser']);
  const openLink = page.getByRole('link', { name: 'Open in browser' });
  await expect(openLink).toHaveAttribute('href', inlineUrl);
  await expect(openLink).toHaveAttribute('target', '_blank');
  await expect(page.locator('.file-meta p').nth(1)).toHaveText('Not previewed: images over 25 MB open in a new tab.');
  await expect(metaLine(page)).toHaveText(/^PNG image\s·\s25\.0 MB\s·\s/);
  await expect(shareSection(page)).not.toHaveAttribute('open');
});

test('Share and verify folds away on pages that show the file, and stays open for other binaries', async ({ page }) => {
  for (const file of ['clip.png', 'clip.mp4', 'clip.mp3', 'doc.pdf']) {
    await open(page, file, fixture(file));
    await expect(shareSection(page), file).not.toHaveAttribute('open');
  }
  for (const [name, body] of [
    ['blob.bin', Buffer.from([0, 1, 2, 255])],
    ['tool', ELF],
  ] as const) {
    await open(page, name, body);
    await expect(shareSection(page), name).toHaveAttribute('open', '');
    await expect(page.locator('.media-preview'), name).toHaveCount(0);
  }
});

test('a name that claims another kind gets a calm warning', async ({ page }) => {
  await open(page, 'invoice.pdf', fixture('clip.png'));
  await expect(warning(page)).toHaveText("This file's name says .pdf, but it is a PNG image.");
  await expect(metaLine(page)).toHaveText(/^PNG image\s·\s/);
  await expect.poll(() => loadedWidth(page.locator('.media-preview img')), 'still shown as what it is').toBe(96);
  await expect(page.getByRole('link', { name: 'Open in browser' })).toHaveCount(0);

  await open(page, 'report.pdf', ELF);
  await expect(warning(page)).toHaveText("This file's name says .pdf, but it is a Linux program.");
  await expect(metaLine(page)).toHaveText(/^Linux program\s·\s/);
  await expect(page.locator('.media-preview')).toHaveCount(0);
});

test('HTML renamed to .png gets no image preview, and is never served as anything but a download', async ({ page }) => {
  const inlineUrl = await open(page, 'photo.png', HTML);
  await expect(page.locator('.media-preview, img, video, audio')).toHaveCount(0);
  await expect(metaLine(page), 'no kind').toHaveText(/^\d+ B\s·\s/);
  await expect(page.locator('#file-contents'), 'shown as text, like any text').toContainText('<script>');

  const served = await page.request.get(inlineUrl);
  expect(served.headers()['content-type']).toBe('application/octet-stream');
  expect(served.headers()['content-disposition']).toMatch(/^attachment;/);
});

test('a right-to-left override in the name is dropped before it can reorder it', async ({ page }) => {
  await open(page, 'invoice\u202Efdp.exe', 'x');
  await expect(page.locator('.file-meta h2')).toHaveText('invoicefdp.exe');
  expect(new URL(page.url()).pathname).toMatch(/\/invoicefdp\.exe$/);
  await expect(page.getByRole('link', { name: 'Download' })).toHaveAttribute('href', /\/invoicefdp\.exe$/);
  expect(await page.content()).not.toContain('\u202E');
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  test('images, players, Open in browser and the warning all render', async ({ page }) => {
    await open(page, 'invoice.pdf', fixture('clip.png'));
    await expect.poll(() => loadedWidth(page.locator('.media-preview img'))).toBe(96);
    await expect(warning(page)).toBeVisible();
    await expect(shareSection(page)).not.toHaveAttribute('open');

    await open(page, 'clip.webm', fixture('clip.webm'));
    await expect.poll(async () => (await metadata(page.locator('.media-preview video'))).ready).toBeGreaterThanOrEqual(1);

    await open(page, 'clip.mp3', fixture('clip.mp3'));
    await expect.poll(async () => (await metadata(page.locator('.media-preview audio'))).ready).toBeGreaterThanOrEqual(1);

    await open(page, 'doc.pdf', fixture('doc.pdf'));
    await expect(page.getByRole('link', { name: 'Open in browser' })).toBeVisible();
  });
});
