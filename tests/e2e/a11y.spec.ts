import { test, expect, Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { batch, dropFiles, shareBatch } from './collection-helpers';
import { openWithWorker, shareFromMenu, tempFile } from './share-menu';
import { ownServer } from './own-server';

// Every rule axe runs by default, failing on serious and critical violations.
// No rule is ignored.
async function expectAccessible(page: Page) {
  const { violations } = await new AxeBuilder({ page }).analyze();
  const blocking = violations
    .filter((violation) => violation.impact === 'serious' || violation.impact === 'critical')
    .map(({ id, impact, help, nodes }) => `${id} (${impact}): ${help}: ${nodes.map((node) => node.target.join(' ')).join(', ')}`);
  expect(blocking, page.url()).toEqual([]);
}

async function share(page: Page, name: string, body: string | Buffer) {
  const response = await page.request.put(`/?name=${encodeURIComponent(name)}`, { data: body });
  expect(response.status()).toBe(201);
  return response.json();
}

const fixture = (file: string) => readFileSync(join(__dirname, 'fixtures', 'media', file));
const longText = Array.from({ length: 200 }, (_, i) => `line ${i + 1} ${'x'.repeat(i % 7 ? 20 : 400)}\n`).join('');

for (const colorScheme of ['light', 'dark'] as const) {
  test.describe(`${colorScheme} mode`, () => {
    test.use({ colorScheme });

    test('the upload page, in file and text mode', async ({ page }) => {
      await page.goto('/');
      await expectAccessible(page);
      await page.click('[data-mode-set="text"]');
      await expectAccessible(page);
    });

    test('the upload page after a share lands, and its share notices', async ({ page }) => {
      await openWithWorker(page);
      await shareFromMenu(page, { files: [tempFile('IMG_0001.jpg', 'shared photo')] });
      await expect(page.locator('#drop-zone span')).toHaveText('IMG_0001.jpg');
      await expectAccessible(page);
      await shareFromMenu(page, { title: 'Example', url: 'https://example.com/a' });
      await expect(page.locator('#text-input')).toHaveValue('Example\nhttps://example.com/a');
      await expectAccessible(page);
      for (const status of ['failed', 'unavailable']) {
        await page.goto(`/?shared=${status}`);
        await expect(page.locator('[data-result] [role="alert"]')).toBeVisible();
        await expectAccessible(page);
      }
    });

    test('the upload result', async ({ page }) => {
      await page.goto('/');
      await page.click('[data-mode-set="text"]');
      await page.fill('#text-input', 'scan me');
      await page.click('button[type="submit"]');
      await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
      await expectAccessible(page);
    });

    test('a long text page, with its share section open', async ({ page }) => {
      await page.goto((await share(page, 'long.log', longText)).download_page_url);
      await expect(page.locator('[data-expand]')).toBeVisible();
      await page.getByText('Share and verify').click();
      await expectAccessible(page);
    });

    // Token colours are ::highlight() styles, which axe cannot see; the
    // theme-contrast spec measures those.
    test('a coloured code page', async ({ page }) => {
      const code = 'fn main() {\n    // greet\n    println!("{}", "hello");\n}\n';
      await page.goto((await share(page, 'main.rs', code)).download_page_url);
      await expect.poll(() => page.evaluate(() => CSS.highlights.size)).toBeGreaterThan(0);
      await expectAccessible(page);
    });

    test('a binary download page', async ({ page }) => {
      await page.goto((await share(page, 'blob.bin', Buffer.from([0, 1, 2, 255]))).download_page_url);
      await expectAccessible(page);
    });

    test('image, video, audio and PDF pages', async ({ page }) => {
      // The image is named .pdf, so its page also carries the name warning
      for (const [name, file] of [
        ['invoice.pdf', 'clip.png'],
        ['clip.mp4', 'clip.mp4'],
        ['clip.mp3', 'clip.mp3'],
        ['doc.pdf', 'doc.pdf'],
      ]) {
        await page.goto((await share(page, name, fixture(file))).download_page_url);
        await expectAccessible(page);
      }
    });

    test('a collection: its upload result with each file\'s Delete link, page, and delete page before and after', async ({ page }) => {
      await page.goto('/');
      await dropFiles(page, batch(4, { images: 2 }));
      await page.click('button[type="submit"]');
      await expect(page.locator('[data-result] h3')).toHaveText('Uploaded', { timeout: 20_000 });
      await page.locator('[data-result] details.file-results summary').click();
      await expect(page.locator('[data-result] .file-results a.file-delete')).toHaveCount(4);
      await expectAccessible(page);

      const created = await shareBatch(page.request, batch(6));
      await page.goto(created.page_url);
      await expect
        .poll(() => page.locator('img.tile-face').evaluateAll((imgs) => imgs.every((img) => (img as HTMLImageElement).complete)))
        .toBe(true);
      await page.getByText('Share and verify').click();
      await expectAccessible(page);
      await page.goto(created.delete_url);
      await expectAccessible(page);
      await page.getByRole('button', { name: 'Delete all files' }).click();
      await expect(page.locator('.card p')).toHaveText('All files deleted.');
      await expectAccessible(page);
    });

    test('the delete page, before and after deleting', async ({ page }) => {
      await page.goto((await share(page, 'doomed.txt', 'bye')).delete_url);
      await expectAccessible(page);
      await page.click('button[type="submit"]');
      await expect(page.locator('body')).toContainText('File deleted.');
      await expectAccessible(page);
    });

    test('error pages', async ({ page }) => {
      expect((await page.goto('/zzz999'))?.status()).toBe(404);
      await expectAccessible(page);
      const { code } = await share(page, 'kept.txt', 'kept');
      expect((await page.goto(`/delete/${code}?token=wrong`))?.status()).toBe(403);
      await expectAccessible(page);
    });
  });
}

test.describe('at phone width', () => {
  test.use({ viewport: { width: 375, height: 720 } });

  test('the upload page and a download page with long links', async ({ page }) => {
    await page.goto('/');
    await expectAccessible(page);
    const name = 'a-very-long-filename-with-no-spaces-to-break-on-anywhere-at-all.bin';
    await page.goto((await share(page, name, Buffer.from([0, 1, 2, 255]))).download_page_url);
    await expectAccessible(page);
    await page.goto((await shareBatch(page.request, batch(3))).page_url);
    await page.getByText('Share and verify').click();
    await expectAccessible(page);
  });
});

test.describe('with UPLOAD_TOKEN set', () => {
  const TOKEN = 'a11y-upload-token';
  let server: Awaited<ReturnType<typeof ownServer>>;

  test.beforeAll(async () => {
    server = await ownServer({ UPLOAD_TOKEN: TOKEN });
  });

  test.afterAll(() => server?.stop());

  test('the upload page with its token field, and the admin token form and list', async ({ page }) => {
    const upload = await page.request.put(`${server.base}/?name=listed.txt`, {
      headers: { 'X-Upload-Token': TOKEN },
      data: 'listed',
    });
    expect(upload.status()).toBe(201);
    for (const colorScheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme });
      await page.goto(server.base);
      await expect(page.locator('#token')).toBeVisible();
      await expectAccessible(page);
      await page.goto(`${server.base}/admin`);
      await expectAccessible(page);
      await page.fill('input[name="token"]', TOKEN);
      await page.click('button[type="submit"]');
      await expect(page.locator('.admin-table')).toContainText('listed.txt');
      await expectAccessible(page);
    }
  });
});
