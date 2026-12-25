import { test, expect, Page } from '@playwright/test';
import { writeFileSync, mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Chromium logs every CSP block to the console. Collecting those catches what
// the functional specs would not notice, such as a blocked favicon.
function collectCspViolations(page: Page): string[] {
  const violations: string[] = [];
  page.on('console', (msg) => {
    if (msg.text().includes('Content Security Policy')) {
      violations.push(msg.text());
    }
  });
  return violations;
}

const stylesheetLoaded = (page: Page) =>
  page.evaluate(() =>
    Array.from(document.styleSheets).some((sheet) => (sheet.href ?? '').includes('/static/app.css')),
  );

test('every page works under the CSP without a violation', async ({ page }) => {
  const violations = collectCspViolations(page);

  const response = await page.goto('/');
  expect(response?.headers()['content-security-policy']).toContain("script-src 'self'");
  expect(await stylesheetLoaded(page)).toBe(true);

  // Upload: XHR, then a result card built with innerHTML around the QR SVG
  const dir = mkdtempSync(join(tmpdir(), 'dksend-csp-'));
  const file = join(dir, 'csp-note.txt');
  writeFileSync(file, 'shown inline under the CSP');
  await page.locator('#file').setInputFiles(file);
  await page.locator('button[type="submit"]').click();
  await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');
  await expect(page.locator('[data-result] .qr-block svg')).toBeVisible();
  const inputs = page.locator('[data-result] .link-row input');
  const pageUrl = await inputs.nth(0).inputValue();
  const deleteUrl = await inputs.nth(3).inputValue();

  await page.goto(pageUrl);
  await expect(page.locator('.qr-block svg')).toBeVisible();
  await expect(page.locator('#file-contents')).toHaveText('shown inline under the CSP');

  // The confirm form posts back to this origin (form-action 'self')
  await page.goto(deleteUrl);
  await page.locator('button[type="submit"]').click();
  await expect(page.locator('body')).toContainText('File deleted.');

  await page.goto('/zzz999');
  await expect(page.locator('body')).toContainText('does not exist');
  expect(await stylesheetLoaded(page)).toBe(true);

  expect(violations).toEqual([]);
});

test('the clipboard fallback still copies under the CSP', async ({ page }) => {
  // Plain-http LAN installs have no navigator.clipboard, so app.js copies
  // through an off-screen textarea it positions via element.style.
  await page.addInitScript(() => {
    Object.defineProperty(Navigator.prototype, 'clipboard', {
      get: () => undefined,
      configurable: true,
    });
  });
  const violations = collectCspViolations(page);

  await page.goto('/');
  const copy = page.locator('[data-copy-from="#cli-quickstart"]');
  await copy.click();
  await expect(copy).toHaveText('Copied!');

  expect(violations).toEqual([]);
});
