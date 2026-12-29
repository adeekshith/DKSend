import { test, expect, Locator, Page } from '@playwright/test';
import { grantClipboard } from './clipboard';

// Shares through the API and returns the download page URL.
async function share(page: Page, name: string, body: string | Buffer): Promise<string> {
  const response = await page.request.put(`/?name=${encodeURIComponent(name)}`, { data: body });
  expect(response.status()).toBe(201);
  return (await response.json()).download_page_url;
}

// Seven lines and no digits, so a digit in copied text is a leaked line
// number. It starts with a blank line (a bare <pre> swallows one) and has a
// run of blank lines, a tab, non-ASCII, markup and a trailing newline.
const NOTE = '\nfirst line\n\n\tafter a tab: café, 東京, 🚀\n\n\nlast line <b>kept</b> & "quoted"\n';
const NOTE_LINES = 7;

const longLog = (lines: number) =>
  Array.from({ length: lines }, (_, i) => `entry ${i + 1} ${'x'.repeat(i % 7 ? 20 : 400)}\n`).join('');

const preview = (page: Page) => page.locator('#file-contents');
const isClipped = (page: Page) => preview(page).evaluate((el) => el.scrollHeight > el.clientHeight);
const scrollsSideways = (page: Page) => preview(page).evaluate((el) => el.scrollWidth > el.clientWidth);
const pageScrollsSideways = (page: Page) =>
  page.evaluate(() => document.documentElement.scrollWidth > document.documentElement.clientWidth);
const clipboard = (page: Page) => page.evaluate(() => navigator.clipboard.readText());

// How a numbered line lays out: the visual lines its text takes, their left
// edges, and where the text area starts, right of the gutter. Zero-width boxes
// (the trailing newline) are not text.
const lineLayout = (page: Page, nth: number) =>
  page.locator('#file-contents .ln').nth(nth).evaluate((line) => {
    const range = document.createRange();
    range.selectNodeContents(line);
    const boxes = Array.from(range.getClientRects()).filter((rect) => rect.width > 0);
    return {
      visualLines: new Set(boxes.map((rect) => Math.round(rect.top))).size,
      lefts: boxes.map((rect) => rect.left),
      textStart: line.getBoundingClientRect().left + parseFloat(getComputedStyle(line).paddingLeft),
    };
  });

test.describe('Copy text', () => {
  test.beforeEach(async ({ context }) => {
    await grantClipboard(context);
  });

  const copyButton = (page: Page) => page.locator('[data-copy-from="#file-contents"]');
  const copiedText = async (page: Page) => {
    await copyButton(page).click();
    await expect(copyButton(page)).toHaveText('Copied!');
    return clipboard(page);
  };

  test('copies exactly the uploaded text', async ({ page }) => {
    await page.goto(await share(page, 'note.txt', NOTE));
    await expect(copyButton(page)).toHaveText('Copy');
    expect(await copiedText(page)).toBe(NOTE);
  });

  test('copies the whole file while the preview is collapsed', async ({ page }) => {
    const log = longLog(200);
    await page.goto(await share(page, 'collapsed.log', log));
    await expect(page.locator('[data-expand]')).toHaveAttribute('aria-expanded', 'false');
    expect(await isClipped(page)).toBe(true);
    expect(await copiedText(page)).toBe(log);
  });

  test('copies the whole file past the 5,000-line cap', async ({ page }) => {
    const text = `\n${'z\n'.repeat(5001)}`;
    await page.goto(await share(page, 'huge-copy.txt', text));
    await expect(page.locator('#file-contents .ln')).toHaveCount(0);
    expect(await copiedText(page)).toBe(text);
  });

  // The parser reads a raw CR LF or lone CR as LF, so these copied as LF
  // until the page wrote each CR as a character reference.
  test('copies CRLF and lone CR line endings exactly', async ({ page }) => {
    const text = '\r\nfirst\r\n\r\n\tsecond, café\r\nold mac\rstill line four\r\nlast\r';
    await page.goto(await share(page, 'crlf.txt', text));
    await expect(page.locator('.content-block > .content-head > span')).toHaveText('6 lines');
    await expect(page.locator('#file-contents .ln')).toHaveCount(6);
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(text);
    expect(await copiedText(page)).toBe(text);
    const heights = await page
      .locator('#file-contents .ln')
      .evaluateAll((lines) => lines.map((line) => Math.round(line.getBoundingClientRect().height)));
    expect(new Set(heights), `line heights: ${heights}`).toEqual(new Set([heights[0]]));
  });

  test('copies CRLF exactly past the 5,000-line cap', async ({ page }) => {
    const text = `\r\n${'z\r\n'.repeat(5001)}`;
    await page.goto(await share(page, 'crlf-huge.txt', text));
    await expect(page.locator('#file-contents .ln')).toHaveCount(0);
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(text);
    expect(await copiedText(page)).toBe(text);
  });

  test('its accessible name says Copied!, then goes back to Copy text', async ({ page }) => {
    await page.goto(await share(page, 'name.txt', NOTE));
    const copy = copyButton(page);
    await expect(copy).toHaveAccessibleName('Copy text');
    await copy.click();
    await expect(copy).toHaveAccessibleName('Copied!');
    await expect(copy).toHaveAccessibleName('Copy text');
  });

  test('sits in the preview toolbar right of Wrap, not in the header', async ({ page }) => {
    await page.goto(await share(page, 'where.txt', NOTE));
    const toolbar = page.locator('.content-block > .content-head');
    const copy = toolbar.getByRole('button', { name: 'Copy text', exact: true });
    await expect(copy, 'a short label, with the full purpose as its name').toHaveText('Copy');
    await expect(page.locator('.file-head').getByRole('button')).toHaveCount(0);
    await expect(page.locator('.file-head .actions > *')).toHaveText(['Download']);
    const wrap = (await toolbar.getByRole('button', { name: 'Wrap' }).boundingBox())!;
    const copyBox = (await copy.boundingBox())!;
    expect(copyBox.x, 'Copy is rightmost, as in the curl block').toBeGreaterThan(wrap.x + wrap.width);
  });

  test('saying Copied! neither moves Wrap nor resizes the button', async ({ page }) => {
    await page.goto(await share(page, 'steady.txt', NOTE));
    const wrap = page.getByRole('button', { name: 'Wrap' });
    await expect(wrap).toBeVisible();
    const wrapBefore = await wrap.boundingBox();
    const copyBefore = (await copyButton(page).boundingBox())!;
    await copiedText(page);
    expect(await wrap.boundingBox()).toEqual(wrapBefore);
    expect((await copyButton(page).boundingBox())!.width).toBe(copyBefore.width);
  });

  // Chromium leaves a block's last newline out of a selection, bare <pre> or
  // not, and Firefox and WebKit may keep it, so everything but that has to
  // survive.
  const SELECTABLE = NOTE.replace(/\n$/, '');
  const selectable = (text: string) => text.replace(/\n$/, '');

  test('selecting the whole preview leaves out the line numbers', async ({ page }) => {
    await page.goto(await share(page, 'select.txt', NOTE));
    await expect(page.locator('#file-contents .ln')).toHaveCount(NOTE_LINES);
    const selected = await preview(page).evaluate((el) => {
      const range = document.createRange();
      range.selectNodeContents(el);
      getSelection()!.removeAllRanges();
      getSelection()!.addRange(range);
      return getSelection()!.toString();
    });
    expect(selectable(selected)).toBe(SELECTABLE);
    await page.keyboard.press('ControlOrMeta+C');
    expect(selectable(await clipboard(page))).toBe(SELECTABLE);
  });

  test('a mouse selection copied with the keyboard carries no line numbers', async ({ page }) => {
    await page.goto(await share(page, 'drag.txt', NOTE));
    const box = (await preview(page).boundingBox())!;
    await page.mouse.move(box.x + 2, box.y + 2);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width - 2, box.y + box.height - 2, { steps: 10 });
    await page.mouse.up();
    await page.keyboard.press('ControlOrMeta+C');
    const copied = await clipboard(page);
    expect(copied).not.toMatch(/\d/);
    expect(selectable(copied)).toBe(SELECTABLE);
  });

  test('blank lines keep the height of a line', async ({ page }) => {
    // Wide enough that the CJK and emoji line never wraps, whatever the fonts
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto(await share(page, 'blank.txt', NOTE));
    const heights = await page
      .locator('#file-contents .ln')
      .evaluateAll((lines) => lines.map((line) => Math.round(line.getBoundingClientRect().height)));
    expect(heights).toHaveLength(NOTE_LINES);
    expect(heights[0]).toBeGreaterThan(0);
    expect(new Set(heights), `line heights: ${heights}`).toEqual(new Set([heights[0]]));
  });
});

test.describe('Wrap', () => {
  const WIDE = `short\n${'y'.repeat(2000)}\n`;

  test("looks pressed when on, like the upload page's File/Text toggle", async ({ page }) => {
    const look = (button: Locator) =>
      button.evaluate((el) => {
        const style = getComputedStyle(el);
        return { background: style.backgroundColor, color: style.color };
      });
    await page.goto('/');
    const pressedTab = await look(page.locator('.mode-tab[aria-pressed="true"]'));
    await page.goto(await share(page, 'look.txt', WIDE));
    const wrap = page.getByRole('button', { name: 'Wrap' });
    const on = await look(wrap);
    await wrap.click();
    await page.mouse.move(0, 0);
    await expect(wrap).toHaveAttribute('aria-pressed', 'false');
    const off = await look(wrap);
    expect(off.background, 'off must look different from on').not.toBe(on.background);
    expect(off.color).not.toBe(on.color);
    expect(on.background, 'on, the same fill as the selected File/Text tab').toBe(pressedTab.background);
    expect(on.color).toBe(pressedTab.color);
  });

  test('wraps by default and toggles with aria-pressed', async ({ page }) => {
    await page.goto(await share(page, 'wide.txt', WIDE));
    const wrap = page.getByRole('button', { name: 'Wrap' });
    await expect(wrap).toHaveAttribute('aria-pressed', 'true');
    expect(await scrollsSideways(page)).toBe(false);
    await wrap.click();
    await expect(wrap).toHaveAttribute('aria-pressed', 'false');
    await expect.poll(() => scrollsSideways(page)).toBe(true);
    await wrap.click();
    await expect(wrap).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(() => scrollsSideways(page)).toBe(false);
  });

  test('is reachable with Tab and toggles with Space and Enter', async ({ page }) => {
    await page.goto(await share(page, 'keys.txt', WIDE));
    const wrap = page.getByRole('button', { name: 'Wrap' });
    await page.getByRole('link', { name: 'Download' }).focus();
    await page.keyboard.press('Tab');
    await expect(wrap).toBeFocused();
    await page.keyboard.press('Space');
    await expect(wrap).toHaveAttribute('aria-pressed', 'false');
    await page.keyboard.press('Enter');
    await expect(wrap).toHaveAttribute('aria-pressed', 'true');
  });

  test.describe('on a phone', () => {
    test.use({ viewport: { width: 390, height: 844 } });

    test('wrapped lines stay right of the line numbers', async ({ page }) => {
      await page.goto(await share(page, 'wrapped.txt', WIDE));
      const { visualLines, lefts, textStart } = await lineLayout(page, 1);
      expect(visualLines, 'the long line should wrap at this width').toBeGreaterThan(1);
      for (const left of lefts) {
        expect(left).toBeGreaterThanOrEqual(textStart - 0.5);
      }
    });

    test('off, a long line stays one line and scrolls inside the preview, not the page', async ({ page }) => {
      await page.goto(await share(page, 'unwrapped.txt', WIDE));
      await page.getByRole('button', { name: 'Wrap' }).click();
      await expect.poll(async () => (await lineLayout(page, 1)).visualLines).toBe(1);
      expect(await scrollsSideways(page)).toBe(true);
      expect(await pageScrollsSideways(page)).toBe(false);
    });
  });
});

test.describe('Show all', () => {
  test('is absent for text that fits', async ({ page }) => {
    await page.goto(await share(page, 'short.txt', NOTE));
    // Wrap shows once app.js has run, so the hidden check is not vacuous
    await expect(page.getByRole('button', { name: 'Wrap' })).toBeVisible();
    await expect(page.locator('[data-expand]')).toBeHidden();
    expect(await isClipped(page)).toBe(false);
  });

  test('lifts the height cap for long text and puts it back', async ({ page }) => {
    await page.goto(await share(page, 'long.log', longLog(200)));
    const cap = page.viewportSize()!.height * 0.6;
    const height = async () => (await preview(page).boundingBox())!.height;
    expect(await height()).toBeLessThanOrEqual(cap + 1);
    expect(await isClipped(page)).toBe(true);

    const showAll = page.getByRole('button', { name: 'Show all 200 lines' });
    await expect(showAll).toHaveAttribute('aria-expanded', 'false');
    await showAll.click();
    const showLess = page.getByRole('button', { name: 'Show less' });
    await expect(showLess).toHaveAttribute('aria-expanded', 'true');
    await expect.poll(() => isClipped(page)).toBe(false);
    expect(await height()).toBeGreaterThan(cap);

    await showLess.click();
    await expect(showAll).toHaveAttribute('aria-expanded', 'false');
    await expect.poll(() => isClipped(page)).toBe(true);
    expect(await height()).toBeLessThanOrEqual(cap + 1);
  });

  test('keeps focus on the toggle, in view, from the keyboard', async ({ page }) => {
    await page.goto(await share(page, 'focus.log', longLog(200)));
    const toggle = page.locator('[data-expand]');
    await toggle.focus();
    await page.keyboard.press('Enter');
    await expect(toggle).toHaveText('Show less');
    await expect(toggle).toBeFocused();
    await toggle.scrollIntoViewIfNeeded();
    await page.keyboard.press('Enter');
    await expect(toggle).toHaveText('Show all 200 lines');
    await expect(toggle).toBeFocused();
    await expect(toggle).toBeInViewport();
  });
});

test.describe('Share and verify', () => {
  test('is closed on a text page and open on a binary page', async ({ page }) => {
    await page.goto(await share(page, 'note.txt', NOTE));
    await expect(page.locator('details.share')).not.toHaveAttribute('open');
    await expect(page.locator('.qr-block')).toBeHidden();

    await page.goto(await share(page, 'blob.bin', Buffer.from([0x00, 0x01, 0x02, 0xff])));
    await expect(page.locator('details.share')).toHaveAttribute('open', '');
    await expect(preview(page)).toHaveCount(0);
    await expect(page.locator('.qr-block svg')).toBeVisible();
  });

  test('opens and closes from the keyboard', async ({ page }) => {
    await page.goto(await share(page, 'keys.txt', NOTE));
    const section = page.locator('details.share');
    await page.locator('details.share > summary').focus();
    await page.keyboard.press('Enter');
    await expect(section).toHaveAttribute('open', '');
    await expect(page.locator('.qr-block svg')).toBeVisible();
    await page.keyboard.press('Space');
    await expect(section).not.toHaveAttribute('open');
  });

  test('once opened, its QR and every copy button work', async ({ page, context }) => {
    await grantClipboard(context);
    await page.goto(await share(page, 'tools.txt', NOTE));
    await page.getByText('Share and verify').click();
    await expect(page.locator('.qr-block svg')).toBeVisible();

    const rows = page.locator('.share .link-row');
    await expect(rows).toHaveCount(3);
    for (let i = 0; i < 3; i++) {
      const value = await rows.nth(i).locator('input').inputValue();
      const copy = rows.nth(i).locator('button');
      await copy.click();
      await expect(copy).toHaveText('Copied!');
      expect(await clipboard(page)).toBe(value);
    }
    const rawUrl = await rows.nth(1).locator('input').inputValue();
    expect((await (await page.request.get(rawUrl)).text())).toBe(NOTE);

    const curlCopy = page.locator('[data-copy-from="#curl-command"]');
    await curlCopy.click();
    await expect(curlCopy).toHaveText('Copied!');
    expect(await clipboard(page)).toBe(`curl -fLOJ '${rawUrl}'`);
  });

  test('labels the curl command as typed, not in capitals', async ({ page }) => {
    await page.goto(await share(page, 'curl-label.txt', NOTE));
    await page.getByText('Share and verify').click();
    await expect(page.locator('.code .content-head > span')).toHaveText('curl', { useInnerText: true });
  });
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
  expect(await preview(page).evaluate((el) => el.textContent)).toBe(text);
});

// The meta line's " · "-separated facts, each with the number of lines it
// spans, and the number of lines the whole meta line spans.
const metaLayout = (page: Page) =>
  page.locator('.file-meta p').evaluate((p) => {
    const lineCount = (range: Range) => {
      const tops = Array.from(range.getClientRects())
        .filter((rect) => rect.width > 0)
        .map((rect) => rect.top)
        .sort((a, b) => a - b);
      return tops.filter((top, i) => i === 0 || top - tops[i - 1] > 8).length;
    };
    const texts: Text[] = [];
    const walker = document.createTreeWalker(p, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) texts.push(walker.currentNode as Text);
    const at = (offset: number): [Text, number] => {
      for (const text of texts) {
        if (offset <= text.length) return [text, offset];
        offset -= text.length;
      }
      throw new Error('offset past the end of the meta line');
    };
    const whole = document.createRange();
    whole.selectNodeContents(p);
    const facts: { fact: string; lines: number }[] = [];
    let start = 0;
    for (const fact of p.textContent!.split(/\s·\s/)) {
      const range = document.createRange();
      range.setStart(...at(start));
      range.setEnd(...at(start + fact.length));
      facts.push({ fact, lines: lineCount(range) });
      start += fact.length + ' · '.length;
    }
    return { lines: lineCount(whole), facts };
  });

test.describe('on a phone, the meta line', () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test('wraps between facts, never inside "expires in N hours"', async ({ page }) => {
    await page.goto(await share(page, 'meta.txt', NOTE));
    await expect(page.locator('.file-meta time')).toHaveText('just now');
    const { lines, facts } = await metaLayout(page);
    expect(lines, 'the meta line should need more than one line at this width').toBeGreaterThan(1);
    expect(facts.map(({ fact }) => fact)).toContainEqual(expect.stringMatching(/^expires in \d+ hours$/));
    for (const { fact, lines: factLines } of facts) {
      expect(factLines, `"${fact}" should stay on one line`).toBe(1);
    }
  });
});

test('the actions sit beside the filename, and stack under it below 720px', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto(await share(page, 'layout.txt', NOTE));
  const download = page.getByRole('link', { name: 'Download' });
  const heading = (await page.locator('.file-head h2').boundingBox())!;
  expect((await download.boundingBox())!.y, 'same row as the filename').toBeLessThan(heading.y + heading.height);

  await page.setViewportSize({ width: 700, height: 844 });
  const meta = (await page.locator('.file-meta').boundingBox())!;
  const actions = (await page.locator('.file-head .actions').boundingBox())!;
  const head = (await page.locator('.file-head').boundingBox())!;
  expect((await download.boundingBox())!.y, 'below the filename and meta line').toBeGreaterThanOrEqual(
    meta.y + meta.height,
  );
  expect(actions.width, 'full width').toBeCloseTo(head.width, 0);
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  test('the text, its line numbers and the UTC time still render', async ({ page }) => {
    await page.goto(await share(page, 'nojs.txt', NOTE));
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(NOTE);
    const lines = page.locator('#file-contents .ln');
    await expect(lines).toHaveCount(NOTE_LINES);
    const number = await lines.nth(2).evaluate((line) => {
      const style = getComputedStyle(line, '::before');
      return { content: style.content, width: parseFloat(style.width) };
    });
    expect(number.content).toBe('counter(line)');
    expect(number.width).toBeGreaterThan(0);
    await expect(page.locator('.file-meta time')).toHaveText(/^\d{1,2} \w{3} \d{4}, \d\d:\d\d UTC$/);
  });

  test('long text scrolls inside the preview, with no dead controls', async ({ page }) => {
    await page.goto(await share(page, 'long.log', longLog(200)));
    expect(await isClipped(page)).toBe(true);
    await expect(page.locator('[data-copy-from="#file-contents"]')).toBeHidden();
    await expect(page.locator('[data-wrap-toggle]')).toBeHidden();
    await expect(page.locator('[data-expand]')).toBeHidden();
  });

  test('Share and verify still opens', async ({ page }) => {
    await page.goto(await share(page, 'nojs-share.txt', NOTE));
    await page.getByText('Share and verify').click();
    await expect(page.locator('details.share')).toHaveAttribute('open', '');
    await expect(page.locator('.share .link-row input').first()).toBeVisible();
    await expect(page.locator('#curl-command')).toBeVisible();
  });
});
