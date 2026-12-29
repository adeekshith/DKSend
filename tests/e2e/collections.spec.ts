import { test, expect, Page } from '@playwright/test';
import { ChildProcess, spawn } from 'node:child_process';
import { mkdtempSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';
import { batch, dropFiles, shareBatch, unzip } from './collection-helpers';

const result = (page: Page) => page.locator('[data-result]');
const linkValue = (page: Page, label: string) =>
  result(page).locator('.link-row', { has: page.locator('.row-label', { hasText: new RegExp(`^${label}$`) }) }).locator('input');

// Drops the files and uploads them as one collection; returns its page link
async function uploadAsOne(page: Page, paths: string[]) {
  await page.goto('/');
  await dropFiles(page, paths);
  await expect(page.locator('#drop-zone span')).toHaveText(`${paths.length} files selected`);
  await expect(page.locator('#one-link')).toBeChecked();
  await page.click('button[type="submit"]');
  await expect(result(page).locator('h3')).toHaveText('Uploaded', { timeout: 20_000 });
  return linkValue(page, 'Page').inputValue();
}

test.describe('one link for many files', () => {
  test('dropping 25 files gives one card with one link', async ({ page }) => {
    const paths = batch(25);
    const pageUrl = await uploadAsOne(page, paths);

    await expect(result(page).locator('.file-card')).toHaveCount(1);
    await expect(result(page).locator('.file-card > p').first()).toHaveText(/^25 files \([\d.]+ KB\), one link$/);
    expect(pageUrl).toMatch(/^http:\/\/localhost:3000\/[a-z1-9]{6,8}$/);
    await expect(result(page).locator('.qr-block svg')).toBeVisible();
    const deleteUrl = await linkValue(page, 'Delete all').inputValue();
    expect(deleteUrl).toMatch(/\/delete\/[a-z1-9]{6,8}\?token=[A-Za-z0-9]{32}$/);
    await expect(result(page).locator('.result-note')).toHaveText('Anyone with the Delete all link can delete every file here.');

    const files = result(page).locator('details.file-results');
    await expect(files).not.toHaveAttribute('open');
    await expect(files.locator('summary')).toHaveText('25 files');
    await files.locator('summary').click();
    await expect(files.locator('li')).toHaveCount(25);
    await expect(files.locator('.notice-danger')).toHaveCount(0);

    const listed = await (await page.request.get(pageUrl, { headers: { Accept: 'application/json' } })).json();
    expect(listed.files.map((file: { filename: string }) => file.filename)).toEqual(paths.map((path) => basename(path)));
  });

  test('a failed file is listed first with its reason, and the rest still land', async ({ page }) => {
    const paths = batch(3, { images: 0 });
    await page.route((url) => url.searchParams.get('name') === 'voice.mp3', (route) =>
      route.fulfill({ status: 507, json: { success: false, error: { code: 'STORAGE_FULL', message: 'Server storage is full. Try again later.' } } }),
    );
    await uploadAsOne(page, paths);
    const files = result(page).locator('details.file-results');
    await expect(files.locator('summary')).toHaveText('3 files · 1 failed');
    await files.locator('summary').click();
    await expect(files.locator('li').first()).toHaveText('voice.mp3 Server storage is full. Try again later.');
    await expect(result(page).locator('.file-card > p').first()).toHaveText(/^2 files /);
  });

  test('the collection page shows a grid with lazy thumbnails and kind labels', async ({ page }) => {
    const paths = batch(25);
    await page.goto(await uploadAsOne(page, paths));

    await expect(page.locator('.file-meta h2')).toHaveText('25 files');
    await expect(page.locator('.file-meta p')).toHaveText(/^[\d.]+ KB\s·\suploaded (just now|\d+ minutes? ago)\s·\sexpires in 23 hours$/);
    const tiles = page.locator('.file-grid .tile');
    await expect(tiles).toHaveCount(25);
    const thumbnails = page.locator('.file-grid img.tile-face');
    await expect(thumbnails).toHaveCount(10);
    for (const img of await thumbnails.all()) {
      await expect(img).toHaveAttribute('loading', 'lazy');
      await expect(img).toHaveAttribute('width', '160');
      await expect(img).toHaveAttribute('height', '160');
      await expect(img).toHaveAttribute('src', /^\/raw\/[a-z1-9]+\/[^/]+\?inline=1$/);
      await img.scrollIntoViewIfNeeded();
      await expect.poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth)).toBeGreaterThan(0);
      const box = (await img.boundingBox())!;
      expect(Math.abs(box.width - box.height), 'square').toBeLessThan(1);
    }
    const kinds = page.locator('.file-grid .tile-kind');
    await expect(kinds).toHaveText(['PDF document', 'MP3 audio', ...Array(13).fill('TXT file')]);

    const report = tiles.filter({ hasText: 'report.pdf' });
    await expect(report.locator('.tile-size')).toHaveText('591 B');
    await report.click();
    await expect(page.locator('.file-meta h2')).toHaveText('report.pdf');
    await expect(page).toHaveURL(/\/[a-z1-9]{6,8}\/report\.pdf$/);
  });

  test('thumbnails reserve their square, so the grid does not move as they load', async ({ page }) => {
    const created = await shareBatch(page.request, batch(6));
    await page.route('**/raw/**', async (route) => {
      await new Promise((resolve) => setTimeout(resolve, 300));
      await route.continue();
    });
    await page.goto(created.page_url, { waitUntil: 'domcontentloaded' });
    const last = page.locator('.file-grid .tile').last();
    const before = (await last.boundingBox())!;
    await expect.poll(() => page.locator('img.tile-face').evaluateAll((imgs) => imgs.every((img) => (img as HTMLImageElement).complete))).toBe(true);
    expect((await last.boundingBox())!.y).toBe(before.y);
  });

  test('Download all saves one zip holding all 25 files', async ({ page }) => {
    const paths = batch(25);
    const pageUrl = await uploadAsOne(page, paths);
    await page.goto(pageUrl);

    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('link', { name: 'Download all (.zip)' }).click(),
    ]);
    expect(download.suggestedFilename()).toBe(`${pageUrl.split('/').pop()}.zip`);
    const entries = unzip(readFileSync((await download.path())!));
    expect([...entries.keys()]).toEqual(paths.map((path) => basename(path)));
    for (const path of paths) {
      expect(entries.get(basename(path))!.equals(readFileSync(path)), basename(path)).toBe(true);
    }
  });

  test('Delete all removes the collection and every file in it', async ({ page }) => {
    const pageUrl = await uploadAsOne(page, batch(4));
    const deleteUrl = await linkValue(page, 'Delete all').inputValue();
    const listed = await (await page.request.get(pageUrl, { headers: { Accept: 'application/json' } })).json();

    await page.goto(deleteUrl);
    await expect(page.locator('.file-meta h2')).toHaveText('4 files');
    await expect(page.locator('.notice-danger')).toHaveText('Deleting all of these files cannot be undone.');
    expect((await page.request.get(pageUrl)).status(), 'opening the link deletes nothing').toBe(200);
    await page.getByRole('button', { name: 'Delete all files' }).click();
    await expect(page.locator('.card p')).toHaveText('All files deleted.');

    expect((await page.request.get(pageUrl)).status()).toBe(404);
    for (const file of listed.files) {
      expect((await page.request.get(file.download_page_url)).status(), file.filename).toBe(404);
    }
  });

  test("a file can be deleted on its own from the card's list", async ({ page }) => {
    const pageUrl = await uploadAsOne(page, batch(3, { images: 0 }));
    await result(page).locator('details.file-results summary').click();
    await expect(result(page).locator('.file-results a.file-delete')).toHaveCount(3);

    const [confirm] = await Promise.all([
      page.waitForEvent('popup'),
      result(page).getByRole('link', { name: 'Delete voice.mp3' }).click(),
    ]);
    await expect(confirm.locator('.file-meta h2')).toHaveText('voice.mp3');
    await confirm.getByRole('button', { name: 'Delete file' }).click();
    await expect(confirm.locator('.card p')).toHaveText('File deleted.');

    const listed = await (await page.request.get(pageUrl, { headers: { Accept: 'application/json' } })).json();
    expect(listed.files.map((file: { filename: string }) => file.filename)).toEqual(['report.pdf', 'note-1.txt']);
  });

  test('with the box unticked, every file still gets its own card and link', async ({ page }) => {
    const paths = batch(3, { images: 1 });
    await page.goto('/');
    await expect(page.locator('#one-link-option')).toBeHidden();
    await page.locator('#file').setInputFiles(paths);
    await expect(page.locator('#one-link-option')).toBeVisible();
    await page.getByLabel('One link for all files').uncheck();
    await page.click('button[type="submit"]');
    await expect(result(page).locator('h3')).toHaveText('Uploaded');
    await expect(result(page).locator('.file-card')).toHaveCount(3);
    await expect(result(page).locator('.row-label', { hasText: 'Delete all' })).toHaveCount(0);
    await expect(result(page).getByRole('link', { name: 'Open download page' })).toHaveCount(3);
  });

  test('one file shows no option and uploads as before', async ({ page }) => {
    await page.goto('/');
    await page.locator('#file').setInputFiles(batch(1, { images: 0 }));
    await expect(page.locator('#one-link-option')).toBeHidden();
    await page.click('button[type="submit"]');
    await expect(result(page).getByRole('link', { name: 'Open download page' })).toHaveCount(1);
  });
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  test('the collection page still shows its grid, thumbnails, Download all and share section', async ({ page }) => {
    const paths = batch(4, { images: 2 });
    const created = await shareBatch(page.request, paths);
    await page.goto(created.page_url);

    await expect(page.locator('.file-grid .tile')).toHaveCount(4);
    for (const img of await page.locator('img.tile-face').all()) {
      await expect.poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth)).toBeGreaterThan(0);
    }
    await expect(page.locator('.tile-kind')).toHaveText(['PDF document', 'MP3 audio']);
    await expect(page.locator('time')).toHaveText(/UTC$/);
    const download = page.getByRole('link', { name: 'Download all (.zip)' });
    await expect(download).toHaveAttribute('href', created.zip_url);
    const zip = await page.request.get(created.zip_url);
    expect(unzip(await zip.body()).size).toBe(4);

    await page.getByText('Share and verify').click();
    await expect(page.locator('.share input')).toHaveValue(created.page_url);
    await expect(page.locator('#curl-command')).toHaveText(`curl -fLOJ '${created.zip_url}'`);
  });
});

// Every other spec shares one server with the limiter off; this one starts
// its own at 60 uploads a minute, so each wait is a second
test.describe('a rate-limited server', () => {
  const port = 3107;
  const base = `http://127.0.0.1:${port}`;
  let server: ChildProcess;

  test.beforeAll(async () => {
    const root = join(__dirname, '..', '..');
    server = spawn(process.env.SERVER_BIN ?? join(root, 'target', 'debug', 'dksend'), [], {
      cwd: root,
      stdio: 'ignore',
      env: {
        ...process.env,
        HOST: '127.0.0.1',
        PORT: String(port),
        DATA_DIR: mkdtempSync(join(tmpdir(), 'dksend-limited-')),
        RATE_LIMIT_UPLOADS_PER_MIN: '60',
        RATE_LIMIT_LOOKUPS_PER_MIN: '0',
      },
    });
    await expect
      .poll(async () => (await fetch(`${base}/healthz`).catch(() => null))?.status, { timeout: 20_000 })
      .toBe(200);
  });

  test.afterAll(() => {
    server?.kill();
  });

  test('a batch that meets the limit waits out Retry-After and every file still lands', async ({ page }) => {
    // Empty this address's bucket, so the page's own requests meet the limit
    let refused;
    for (let i = 0; i < 200 && !refused; i++) {
      const response = await page.request.put(`${base}/?name=filler.txt`, { data: 'x' });
      if (response.status() === 429) {
        refused = response;
      }
    }
    expect(refused?.headers()['retry-after'], 'a minute shared by 60 uploads').toBe('1');

    await page.goto(`${base}/`);
    const paths = batch(3, { images: 1 });
    await page.locator('#file').setInputFiles(paths);
    await page.click('button[type="submit"]');
    await expect(result(page)).toContainText('Waiting for the server…');
    await expect(result(page).locator('h3')).toHaveText('Uploaded', { timeout: 20_000 });
    await expect(result(page).locator('.file-card')).toHaveCount(1);
    await expect(result(page).locator('details.file-results summary')).toHaveText('3 files');

    const listed = await (await page.request.get(await linkValue(page, 'Page').inputValue(), {
      headers: { Accept: 'application/json' },
    })).json();
    expect(listed.files).toHaveLength(3);
  });
});
