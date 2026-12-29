import { test, expect } from '@playwright/test';
import { writeFileSync, mkdtempSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';
import { ownServer } from './own-server';

// The shared server runs without UPLOAD_TOKEN
const TOKEN = 'e2e-upload-token';
let server: Awaited<ReturnType<typeof ownServer>>;

test.beforeAll(async () => {
  server = await ownServer({ UPLOAD_TOKEN: TOKEN });
});

test.afterAll(() => server?.stop());

test.describe('upload authentication', () => {
  test('upload page shows the token field and header hint', async ({ page }) => {
    await page.goto(server.base);
    await expect(page.locator('#token')).toBeVisible();
    await expect(page.locator('.notes pre')).toContainText('X-Upload-Token');
  });

  test('uploads with the correct token', async ({ page }) => {
    await page.goto(server.base);
    const dir = mkdtempSync(join(tmpdir(), 'e2e-'));
    const filePath = join(dir, 'authed.txt');
    writeFileSync(filePath, 'authenticated upload');

    await page.locator('#file').setInputFiles(filePath);
    await page.fill('#token', TOKEN);
    await page.click('button[type="submit"]');

    await expect(page.locator('[data-result] h3')).toHaveText('Uploaded');

    // Downloads stay public: fetch the raw URL without any token
    const inputs = page.locator('[data-result] .link-row input');
    const rawUrl = await inputs.nth(1).inputValue();
    const response = await page.request.get(rawUrl);
    expect(response.status()).toBe(200);
    expect(await response.text()).toBe('authenticated upload');
  });

  test('shows the server message for a wrong token', async ({ page }) => {
    await page.goto(server.base);
    const dir = mkdtempSync(join(tmpdir(), 'e2e-'));
    const filePath = join(dir, 'denied.txt');
    writeFileSync(filePath, 'should not upload');

    await page.locator('#file').setInputFiles(filePath);
    await page.fill('#token', 'wrong-token');
    await page.click('button[type="submit"]');

    await expect(page.locator('[data-result]')).toContainText('requires an upload token');
    await expect(page.locator('#upload-form')).toBeVisible();
  });
});
