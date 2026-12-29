import { test, expect, Page } from '@playwright/test';
import { randomBytes } from 'node:crypto';
import { copyFileSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { media, shareBatch } from './collection-helpers';
import { emptyUploadBucket, ownServer } from './own-server';

// Runs in Chromium, Firefox and WebKit (see playwright.config.ts): each
// engine treats a reply that arrives while it is still sending its own way.

// page.route must see the uploads, and #25's service worker would take them
test.use({ serviceWorkers: 'block' });

const TOKEN = 'limits-token';
const MB = 1024 * 1024;
const result = (page: Page) => page.locator('[data-result]');

function bigFiles(count: number, megabytes: number): string[] {
  const dir = mkdtempSync(join(tmpdir(), 'dksend-big-'));
  return Array.from({ length: count }, (_, index) => {
    const path = join(dir, `video-${index + 1}.bin`);
    writeFileSync(path, randomBytes(megabytes * MB));
    return path;
  });
}

async function pickFiles(page: Page, base: string, paths: string[], token: string) {
  await page.goto(`${base}/`);
  await page.locator('#token').fill(token);
  await page.locator('#file').setInputFiles(paths);
}

async function pickAndUpload(page: Page, base: string, paths: string[], token: string) {
  await pickFiles(page, base, paths, token);
  await page.click('button[type="submit"]');
}

test.describe('uploads at the limits', () => {
  let server: Awaited<ReturnType<typeof ownServer>>;

  test.beforeEach(async () => {
    // One upload back every 3 s, more than a slow browser takes between files
    server = await ownServer({ UPLOAD_TOKEN: TOKEN, RATE_LIMIT_UPLOADS_PER_MIN: '20', RATE_LIMIT_LOOKUPS_PER_MIN: '0' });
  });

  test.afterEach(() => {
    server?.stop();
  });

  test('a batch of 8 MB files that meets the limit waits out Retry-After and every file lands', async ({ page }) => {
    await pickFiles(page, server.base, bigFiles(3, 8), TOKEN);
    // Emptied last, so loading the page and 24 MB of files can't refill it
    await emptyUploadBucket(page.request, server.base, { 'X-Upload-Token': TOKEN });
    await page.click('button[type="submit"]');

    await expect(result(page)).toContainText('It asked for a pause.');
    await expect(result(page).locator('h3')).toHaveText('Uploaded', { timeout: 30_000 });
    await expect(result(page).locator('details.file-results summary')).toHaveText('3 files');
  });

  test("a refused 20 MB upload shows the server's reason, not a dropped connection", async ({ page }) => {
    await pickAndUpload(page, server.base, bigFiles(1, 20), 'wrong-token');

    await expect(result(page).locator('.notice-danger')).toContainText('This server requires an upload token', {
      timeout: 15_000,
    });
    await expect(result(page)).not.toContainText('Network error');
  });

  test('a dropped connection is retried and the 8 MB file lands', async ({ page }) => {
    let dropped = 0;
    await page.route(
      (url) => url.searchParams.get('name') === 'video-1.bin',
      (route) => (dropped++ === 0 ? route.abort('connectionreset') : route.continue()),
    );
    await pickAndUpload(page, server.base, bigFiles(1, 8), TOKEN);

    await expect(result(page)).toContainText('The connection dropped. Retrying video-1.bin in 1 s.');
    await expect(result(page).locator('h3')).toHaveText('Uploaded', { timeout: 15_000 });
    await expect(result(page).getByRole('link', { name: 'Open download page' })).toHaveCount(1);
    expect(dropped).toBe(2);
  });
});

test('a 25-image collection opened three times at the default lookup limit shows every thumbnail', async ({ page }) => {
  const server = await ownServer({ RATE_LIMIT_UPLOADS_PER_MIN: '0' });
  try {
    const dir = mkdtempSync(join(tmpdir(), 'dksend-thumbs-'));
    const images = Array.from({ length: 25 }, (_, index) => {
      const path = join(dir, `photo-${index + 1}.png`);
      copyFileSync(media('clip.png'), path);
      return path;
    });
    const created = await shareBatch(page.request, images, server.base);

    for (let view = 1; view <= 3; view++) {
      await page.goto(created.page_url);
      const thumbnails = page.locator('img.tile-face');
      await expect(thumbnails).toHaveCount(25);
      for (const img of await thumbnails.all()) {
        await img.scrollIntoViewIfNeeded();
        await expect
          .poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth), {
            message: `view ${view}: ${await img.getAttribute('src')}`,
          })
          .toBeGreaterThan(0);
      }
    }
  } finally {
    server.stop();
  }
});
