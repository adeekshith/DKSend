import { test, expect, Page } from '@playwright/test';
import { batch, shareBatch } from './collection-helpers';

// Each readonly link field is named for what it holds; the row label beside
// it is a plain span, which names nothing
async function expectNamedLinkFields(page: Page, names: string[]) {
  const fields = page.locator('.link-row input');
  await expect(fields).toHaveCount(names.length);
  for (const [index, name] of names.entries()) {
    await expect(fields.nth(index)).toHaveAccessibleName(name);
  }
}

test.describe('accessible names and roles', () => {
  test('the mode toggle is a pair of toggle buttons, not a tablist', async ({ page }) => {
    await page.goto('/');
    expect(await page.locator('[role="tablist"]').count(), 'no tabpanels exist to justify tabs')
      .toBe(0);
    expect(await page.locator('[aria-selected]').count(), 'aria-selected is invalid on a button')
      .toBe(0);

    const file = page.locator('[data-mode-set="file"]');
    const text = page.locator('[data-mode-set="text"]');
    await expect(file).toHaveAttribute('aria-pressed', 'true');
    await expect(text).toHaveAttribute('aria-pressed', 'false');

    await text.click();
    await expect(file).toHaveAttribute('aria-pressed', 'false');
    await expect(text).toHaveAttribute('aria-pressed', 'true');
  });

  test('every link field in the result cards and share sections has a name', async ({ page }) => {
    const [single] = batch(1, { images: 0 });
    await page.goto('/');
    await page.locator('#file').setInputFiles(single);
    await page.click('button[type="submit"]');
    await expectNamedLinkFields(page, ['Page link', 'Raw link', 'SHA-256', 'Delete link']);

    await page.goto(await page.locator('.link-row input').first().inputValue());
    await page.getByText('Share and verify').click();
    await expectNamedLinkFields(page, ['Page link', 'Raw link', 'SHA-256']);

    await page.goto('/');
    await page.locator('#file').setInputFiles(batch(2, { images: 0 }));
    await page.click('button[type="submit"]');
    await expectNamedLinkFields(page, ['Page link', 'Delete all link']);

    const created = await shareBatch(page.request, batch(2, { images: 1 }));
    await page.goto(created.page_url);
    await page.getByText('Share and verify').click();
    await expectNamedLinkFields(page, ['Page link']);
  });
});
