import { test, expect, Page } from '@playwright/test';

// Shares through the API and returns the download page URL.
async function share(page: Page, name: string, body: string | Buffer): Promise<string> {
  const response = await page.request.put(`/?name=${encodeURIComponent(name)}`, { data: body });
  expect(response.status()).toBe(201);
  return (await response.json()).download_page_url;
}

// Starts with a blank line, which a bare <pre> would swallow, and keeps runs
// of blank lines, indentation and markup.
const NOTE = '\nfirst line\n\n  indented, after a blank line\n\n\nlast line <b>kept</b>\n';

const longLog = (lines: number) =>
  Array.from({ length: lines }, (_, i) => `entry ${i + 1} ${'x'.repeat(i % 7 ? 20 : 400)}\n`).join('');

const isClipped = (page: Page) =>
  page.locator('#file-contents').evaluate((el) => el.scrollHeight > el.clientHeight);

test('Copy text copies exactly the uploaded text', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await page.goto(await share(page, 'note.txt', NOTE));
  // Not by name: the name changes to Copied! on click
  const copy = page.locator('[data-copy-from="#file-contents"]');
  await expect(copy).toHaveText('Copy text');
  await copy.click();
  await expect(copy).toHaveText('Copied!');
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(NOTE);
});

test('line numbers stay out of selected and copied text', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await page.goto(await share(page, 'select.txt', NOTE));
  await expect(page.locator('#file-contents .ln')).toHaveCount(7);
  expect(
    await page.locator('#file-contents .ln').first().evaluate((el) => getComputedStyle(el, '::before').content),
  ).toBe('counter(line)');

  const selected = await page.evaluate(() => {
    const range = document.createRange();
    range.selectNodeContents(document.getElementById('file-contents')!);
    getSelection()!.removeAllRanges();
    getSelection()!.addRange(range);
    return getSelection()!.toString();
  });
  // Chromium leaves a block's last newline out of a selection, bare <pre> or
  // not, so everything but that must survive: no numbers, no extra newlines.
  const selectable = NOTE.replace(/\n$/, '');
  expect(selected).toBe(selectable);
  await page.keyboard.press('ControlOrMeta+C');
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(selectable);
});

test('blank lines keep the height of a line', async ({ page }) => {
  await page.goto(await share(page, 'blank.txt', NOTE));
  const heights = await page
    .locator('#file-contents .ln')
    .evaluateAll((lines) => lines.map((line) => Math.round(line.getBoundingClientRect().height)));
  expect(heights[0]).toBeGreaterThan(0);
  expect(new Set(heights), `line heights: ${heights}`).toEqual(new Set([heights[0]]));
});

test('wrapped lines stay right of the line numbers', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(await share(page, 'wrapped.txt', `${'w'.repeat(300)}\n`));
  const { lefts, textStart } = await page.locator('#file-contents .ln').evaluate((line) => {
    const range = document.createRange();
    range.selectNodeContents(line);
    return {
      lefts: Array.from(range.getClientRects()).map((rect) => rect.left),
      textStart: line.getBoundingClientRect().left + parseFloat(getComputedStyle(line).paddingLeft),
    };
  });
  expect(lefts.length, 'the line should wrap at this width').toBeGreaterThan(1);
  for (const left of lefts) {
    expect(left).toBeGreaterThanOrEqual(textStart - 0.5);
  }
});

test('Wrap toggles wrapping and its pressed state', async ({ page }) => {
  await page.goto(await share(page, 'wide.txt', `short\n${'y'.repeat(2000)}\n`));
  const wrap = page.getByRole('button', { name: 'Wrap' });
  const scrollsSideways = () =>
    page.locator('#file-contents').evaluate((el) => el.scrollWidth > el.clientWidth);

  await expect(wrap).toHaveAttribute('aria-pressed', 'true');
  expect(await scrollsSideways()).toBe(false);
  await wrap.click();
  await expect(wrap).toHaveAttribute('aria-pressed', 'false');
  expect(await scrollsSideways()).toBe(true);
  await wrap.click();
  await expect(wrap).toHaveAttribute('aria-pressed', 'true');
  expect(await scrollsSideways()).toBe(false);
});

test('Show all appears only for text taller than the preview', async ({ page }) => {
  await page.goto(await share(page, 'short.txt', NOTE));
  // The Wrap button shows once app.js has run, so the hidden check is not vacuous
  await expect(page.getByRole('button', { name: 'Wrap' })).toBeVisible();
  await expect(page.locator('[data-expand]')).toBeHidden();

  await page.goto(await share(page, 'long.log', longLog(200)));
  const box = await page.locator('#file-contents').boundingBox();
  expect(box!.height).toBeLessThanOrEqual(page.viewportSize()!.height * 0.6 + 1);
  expect(await isClipped(page)).toBe(true);

  const showAll = page.getByRole('button', { name: 'Show all 200 lines' });
  await expect(showAll).toHaveAttribute('aria-expanded', 'false');
  await showAll.click();
  const showLess = page.getByRole('button', { name: 'Show less' });
  await expect(showLess).toHaveAttribute('aria-expanded', 'true');
  expect(await isClipped(page)).toBe(false);
  await showLess.click();
  await expect(showAll).toBeVisible();
  expect(await isClipped(page)).toBe(true);
});

test('the share section is closed on text pages and open on binary ones', async ({ page }) => {
  await page.goto(await share(page, 'note.txt', NOTE));
  const section = page.locator('details.share');
  await expect(section).not.toHaveAttribute('open');
  await expect(page.locator('.qr-block')).toBeHidden();
  await page.getByText('Share and verify').click();
  await expect(section).toHaveAttribute('open', '');
  await expect(page.locator('.qr-block svg')).toBeVisible();

  await page.goto(await share(page, 'blob.bin', Buffer.from([0x00, 0x01, 0x02, 0xff])));
  await expect(page.locator('details.share')).toHaveAttribute('open', '');
  await expect(page.locator('#file-contents')).toHaveCount(0);
  await expect(page.locator('.qr-block svg')).toBeVisible();
});

test('the upload time reads as relative, with the local time on hover', async ({ page }) => {
  await page.goto(await share(page, 'when.txt', NOTE));
  const time = page.locator('.file-meta time');
  await expect(time).toHaveText('just now');
  await expect(time).toHaveAttribute('datetime', /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/);
  await expect(time).toHaveAttribute('title', /\d/);
});

test('past 5,000 lines the preview is unnumbered but still exact', async ({ page }) => {
  const text = `\n${'z\n'.repeat(5001)}`;
  await page.goto(await share(page, 'huge.txt', text));
  await expect(page.locator('.content-block .content-head')).toContainText('5002 lines');
  await expect(page.locator('#file-contents .ln')).toHaveCount(0);
  expect(await page.locator('#file-contents').evaluate((el) => el.textContent)).toBe(text);
});

test('the actions sit beside the filename, and under it on a phone', async ({ page }) => {
  const url = await share(page, 'layout.txt', NOTE);
  await page.goto(url);
  const heading = (await page.locator('.file-head h2').boundingBox())!;
  let download = (await page.getByRole('link', { name: 'Download' }).boundingBox())!;
  expect(download.y, 'same row as the filename').toBeLessThan(heading.y + heading.height);

  await page.setViewportSize({ width: 390, height: 844 });
  const meta = (await page.locator('.file-meta').boundingBox())!;
  const actions = (await page.locator('.file-head .actions').boundingBox())!;
  const head = (await page.locator('.file-head').boundingBox())!;
  download = (await page.getByRole('link', { name: 'Download' }).boundingBox())!;
  expect(download.y, 'below the filename and meta line').toBeGreaterThanOrEqual(meta.y + meta.height);
  expect(actions.width, 'full width').toBeCloseTo(head.width, 0);
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  test('long text scrolls inside the preview, with no dead controls', async ({ page }) => {
    await page.goto(await share(page, 'long.log', longLog(200)));
    expect(await isClipped(page)).toBe(true);
    await expect(page.locator('[data-wrap-toggle]')).toBeHidden();
    await expect(page.locator('[data-expand]')).toBeHidden();
    await expect(page.locator('.file-meta time')).toHaveText(/^\d{1,2} \w{3} \d{4}, \d\d:\d\d UTC$/);
  });
});
