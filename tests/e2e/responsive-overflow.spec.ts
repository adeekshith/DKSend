import { test, expect, Page } from '@playwright/test';
import { readFileSync, writeFileSync, mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { batch, shareBatch } from './collection-helpers';

// A page that scrolls sideways on a phone is a layout bug, not a style
// preference: the content is genuinely unreachable without panning. The cause
// here was a grid track that could not shrink below its item's min-content,
// where the item held an unwrapped curl command.

const NARROW = { width: 375, height: 720 };

async function horizontalOverflow(page: Page): Promise<number> {
  return page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
}

// Names the widest offenders so a regression says *what* overflowed.
async function offenders(page: Page): Promise<string[]> {
  return page.evaluate(() => {
    const vw = document.documentElement.clientWidth;
    return Array.from(document.querySelectorAll('*'))
      .filter((el) => el.getBoundingClientRect().right > vw + 0.5)
      .map((el) => {
        const cls = String(el.className || '').trim().split(/\s+/).filter(Boolean).join('.');
        return `${el.tagName.toLowerCase()}${cls ? '.' + cls : ''}`;
      });
  });
}

async function expectNoSidewaysScroll(page: Page, where: string) {
  const overflow = await horizontalOverflow(page);
  expect(overflow, `${where} overflows by ${overflow}px: ${(await offenders(page)).join(', ')}`)
    .toBeLessThanOrEqual(0);
}

test.describe('narrow viewport', () => {
  test.use({ viewport: NARROW });

  test('the upload page does not scroll sideways', async ({ page }) => {
    await page.goto('/');
    await expectNoSidewaysScroll(page, 'upload page');
  });

  test('the upload result panel does not scroll sideways', async ({ page }) => {
    await page.goto('/');
    const dir = mkdtempSync(join(tmpdir(), 'dksend-narrow-'));
    const file = join(dir, 'narrow.txt');
    writeFileSync(file, 'narrow viewport upload');
    await page.locator('#file').setInputFiles(file);
    await page.locator('button[type="submit"]').click();
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    await expectNoSidewaysScroll(page, 'upload result');
  });

  // The download page carries the long links, the SHA-256 hash, and its own
  // curl block, so it has more chances to overflow than the upload page.
  test('the download page does not scroll sideways', async ({ page }) => {
    await page.goto('/');
    const dir = mkdtempSync(join(tmpdir(), 'dksend-narrow-'));
    const file = join(dir, 'a-fairly-long-download-filename.txt');
    writeFileSync(file, 'hello from a narrow viewport');
    await page.locator('#file').setInputFiles(file);
    await page.locator('button[type="submit"]').click();
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');

    const href = await page.locator('[data-result] a').first().getAttribute('href');
    await page.goto(href!);
    await expectNoSidewaysScroll(page, 'download page');
  });

  test('a text page with a long name and long lines does not scroll sideways, wrapped or not', async ({ page }) => {
    const name = 'a-very-long-filename-with-no-spaces-to-break-on-anywhere-at-all.log';
    const text = Array.from({ length: 40 }, (_, i) => `${i} ${'w'.repeat(300)}\n`).join('');
    const upload = await page.request.put(`/?name=${name}`, { data: text });
    await page.goto((await upload.json()).download_page_url);
    await expectNoSidewaysScroll(page, 'text page, wrapped');

    const wrap = page.getByRole('button', { name: 'Wrap' });
    await wrap.click();
    await expect(wrap).toHaveAttribute('aria-pressed', 'false');
    await expectNoSidewaysScroll(page, 'text page, unwrapped');

    await page.getByText('Share and verify').click();
    await expect(page.locator('.qr-block svg')).toBeVisible();
    await expectNoSidewaysScroll(page, 'text page, share section open');
  });

  test('pages that show an image, video, audio or a PDF do not scroll sideways', async ({ page }) => {
    const longName = 'a-very-long-filename-with-no-spaces-to-break-on-anywhere-at-all';
    for (const [name, file] of [
      [`${longName}.png`, 'wide.png'],
      [`${longName}.png`, 'tall.png'],
      ['clip.mp4', 'clip.mp4'],
      ['clip.mp3', 'clip.mp3'],
      // A PDF named .png: the warning and Open in browser, under a long name
      [`${longName}.png`, 'doc.pdf'],
    ]) {
      const body = readFileSync(join(__dirname, 'fixtures', 'media', file));
      const upload = await page.request.put(`/?name=${name}`, { data: body });
      await page.goto((await upload.json()).download_page_url);
      await expectNoSidewaysScroll(page, `${file} as ${name}`);
    }
  });

  test('the 404 page does not scroll sideways', async ({ page }) => {
    await page.goto('/definitely-not-a-code');
    await expectNoSidewaysScroll(page, '404 page');
  });
});

test.describe('390 px phone', () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test('the upload page with the one-link option does not scroll sideways', async ({ page }) => {
    await page.goto('/');
    await page.locator('#file').setInputFiles(batch(2, { images: 0 }));
    await expect(page.locator('#one-link-option')).toBeVisible();
    await expectNoSidewaysScroll(page, 'upload page, one-link option shown');
  });

  test('the one-link result card does not scroll sideways, files open or not', async ({ page }) => {
    await page.goto('/');
    await page.locator('#file').setInputFiles(batch(3, { images: 2, longNames: true }));
    await page.locator('button[type="submit"]').click();
    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
    await expectNoSidewaysScroll(page, 'one-link result');
    await page.locator('.file-results summary').click();
    await expectNoSidewaysScroll(page, 'one-link result, files listed');
  });

  test('the collection page does not scroll sideways, share section open or not', async ({ page }) => {
    const created = await shareBatch(page.request, batch(6, { images: 3, longNames: true }));
    await page.goto(created.page_url);
    await expectNoSidewaysScroll(page, 'collection page');
    await page.getByText('Share and verify').click();
    await expect(page.locator('.qr-block svg')).toBeVisible();
    await expectNoSidewaysScroll(page, 'collection page, share section open');
  });
});
