import { test, expect, Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { grantClipboard } from './clipboard';

// Shares through the API and returns the download page URL.
async function share(page: Page, name: string, body: string | Buffer): Promise<string> {
  const response = await page.request.put(`/?name=${encodeURIComponent(name)}`, { data: body });
  expect(response.status()).toBe(201);
  return (await response.json()).download_page_url;
}

const RUST = `/* A block comment
   over two lines */
fn main() {
    let greeting = "hello, café 東京 🚀";
    println!("{greeting} <b>&amp;</b>"); // done
}
`;

const PYTHON = `def greet(name):
    """Say hello.

    Twice, if asked."""
    return f"hello {name} " * 2  # twice
`;

const JSON_TEXT = '{"name": "dksend", "port": 3000, "tls": false, "tags": ["a", null]}\n';

// Lines of `let xNNNN = "…";`, 62 bytes each
const rustLines = (count: number) =>
  Array.from({ length: count }, (_, i) => `let x${String(i).padStart(4, '0')} = "${'y'.repeat(46)}";\n`).join('');

const preview = (page: Page) => page.locator('#file-contents');
const highlightCount = (page: Page) => page.evaluate(() => CSS.highlights.size);
const clipboard = (page: Page) => page.evaluate(() => navigator.clipboard.readText());

// Each registered highlight's name, with the text of each of its ranges.
const highlighted = (page: Page) =>
  page.evaluate(() =>
    Object.fromEntries(
      Array.from(CSS.highlights, ([name, ranges]) => [
        name,
        Array.from(ranges, (range) => {
          if (range.startContainer !== range.endContainer) {
            throw new Error(`${name} has a range across nodes`);
          }
          return (range.startContainer as Text).data.slice(range.startOffset, range.endOffset);
        }),
      ]),
    ),
  );

async function openColoured(page: Page, name: string, text: string) {
  await page.goto(await share(page, name, text));
  await expect.poll(() => highlightCount(page)).toBeGreaterThan(0);
  return highlighted(page);
}

// A page whose preview is never coloured: no grammar named, no highlighter
// script, no highlights once app.js has run.
async function expectUncoloured(page: Page) {
  await expect(page.getByRole('button', { name: 'Wrap' })).toBeVisible();
  expect(await preview(page).getAttribute('data-lang')).toBeNull();
  await expect(page.locator('script[src*="prism"], script[src*="highlight"]')).toHaveCount(0);
  expect(await highlightCount(page)).toBe(0);
}

test.describe('a coloured preview', () => {
  test('of Rust colours keywords, names, strings and a comment over two lines', async ({ page }) => {
    const tokens = await openColoured(page, 'main.rs', RUST);
    expect(tokens['tok-keyword']).toEqual(expect.arrayContaining(['fn', 'let']));
    expect(tokens['tok-function']).toEqual(expect.arrayContaining(['main', 'println!']));
    expect(tokens['tok-string']).toEqual(
      expect.arrayContaining(['"hello, café 東京 🚀"', '"{greeting} <b>&amp;</b>"']),
    );
    expect(tokens['tok-comment']).toEqual(
      expect.arrayContaining(['/* A block comment\n', '   over two lines */', '// done']),
    );
  });

  test('of Python colours a docstring over three lines and leaves interpolated code plain', async ({ page }) => {
    const tokens = await openColoured(page, 'greet.py', PYTHON);
    expect(tokens['tok-keyword']).toEqual(expect.arrayContaining(['def', 'return']));
    expect(tokens['tok-function']).toContain('greet');
    expect(tokens['tok-string']).toEqual(
      expect.arrayContaining(['"""Say hello.\n', '\n', '    Twice, if asked."""', 'f"hello ', ' "']),
    );
    expect(tokens['tok-comment']).toContain('# twice');
    expect(Object.values(tokens).flat()).not.toContain('name');
  });

  test('of JSON colours keys, strings, numbers and literals', async ({ page }) => {
    const tokens = await openColoured(page, 'config.json', JSON_TEXT);
    expect(tokens['tok-property']).toEqual(expect.arrayContaining(['"name"', '"port"', '"tags"']));
    expect(tokens['tok-string']).toEqual(expect.arrayContaining(['"dksend"', '"a"']));
    expect(tokens['tok-number']).toEqual(expect.arrayContaining(['3000', 'false', 'null']));
  });

  test('leaves the text, its line spans, Copy and selection exactly as they were', async ({ page, context }) => {
    await grantClipboard(context);
    const text = `\n${RUST}\t// after a tab\nfn z() {}\n`;
    await page.goto(await share(page, 'plain.txt', text));
    const plainMarkup = await preview(page).innerHTML();

    await openColoured(page, 'same.rs', text);
    expect(await preview(page).innerHTML()).toBe(plainMarkup);
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(text);

    const copy = page.locator('[data-copy-from="#file-contents"]');
    await copy.click();
    await expect(copy).toHaveText('Copied!');
    expect(await clipboard(page)).toBe(text);

    const selected = await preview(page).evaluate((el) => {
      const range = document.createRange();
      range.selectNodeContents(el);
      getSelection()!.removeAllRanges();
      getSelection()!.addRange(range);
      return getSelection()!.toString();
    });
    // Chromium leaves out the last newline, and Firefox and WebKit may keep it
    expect(selected.replace(/\n$/, ''), 'no line numbers').toBe(text.replace(/\n$/, ''));
  });

  test('keeps Wrap and Show all working', async ({ page }) => {
    const text = Array.from({ length: 200 }, (_, i) =>
      i === 1 ? `let wide = "${'w'.repeat(2000)}";\n` : `let line${i} = ${i};\n`,
    ).join('');
    const before = await openColoured(page, 'long.rs', text);
    const scrollsSideways = () => preview(page).evaluate((el) => el.scrollWidth > el.clientWidth);
    const isClipped = () => preview(page).evaluate((el) => el.scrollHeight > el.clientHeight);

    const wrap = page.getByRole('button', { name: 'Wrap' });
    expect(await scrollsSideways()).toBe(false);
    await wrap.click();
    await expect(wrap).toHaveAttribute('aria-pressed', 'false');
    await expect.poll(scrollsSideways).toBe(true);
    await wrap.click();
    await expect(wrap).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(scrollsSideways).toBe(false);

    expect(await isClipped()).toBe(true);
    await page.getByRole('button', { name: 'Show all 200 lines' }).click();
    await expect(page.getByRole('button', { name: 'Show less' })).toHaveAttribute('aria-expanded', 'true');
    await expect.poll(isClipped).toBe(false);

    expect(await highlighted(page)).toEqual(before);
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(text);
  });

  test('of a file just under 100 KB still happens', async ({ page }) => {
    const text = rustLines(1600);
    expect(Buffer.byteLength(text)).toBeLessThan(100 * 1024);
    const started = Date.now();
    const tokens = await openColoured(page, 'under-cap.rs', text);
    test.info().annotations.push({ type: 'coloured after', description: `${Date.now() - started} ms` });
    expect(tokens['tok-keyword']).toHaveLength(1600);
  });
});

test.describe('no colouring', () => {
  test('for a file over 100 KB or 5,000 lines', async ({ page }) => {
    const overBytes = rustLines(1700);
    expect(Buffer.byteLength(overBytes)).toBeGreaterThan(100 * 1024);
    await page.goto(await share(page, 'over-bytes.rs', overBytes));
    await expectUncoloured(page);
    await expect(page.locator('#file-contents .ln')).toHaveCount(1700);

    await page.goto(await share(page, 'over-lines.rs', 'x;\n'.repeat(5001)));
    await expectUncoloured(page);
  });

  // Negative cases run first, in a fresh context, so the scripts cannot come
  // from the cache unseen; the Rust page at the end shows the check sees them.
  test('and no highlighter download, without a known language', async ({ page }) => {
    const fetched: string[] = [];
    page.on('request', (request) => fetched.push(new URL(request.url()).pathname));
    const png = readFileSync(join(__dirname, 'fixtures', 'media', 'clip.png'));
    for (const [name, body] of [
      ['notes.txt', RUST],
      ['README', RUST],
      ['blob.rs', Buffer.from([0x00, 0x01, 0x02, 0xff])],
      ['picture.rs', png],
    ] as const) {
      await page.goto(await share(page, name, body));
      await page.waitForLoadState('load');
      await expect(page.locator('script[src*="prism"], script[src*="highlight"]')).toHaveCount(0);
      expect(await highlightCount(page)).toBe(0);
    }
    expect(fetched).toContain('/static/app.js');
    expect(fetched.filter((path) => /prism|highlight/.test(path))).toEqual([]);

    await openColoured(page, 'main.rs', RUST);
    expect(fetched).toEqual(expect.arrayContaining(['/static/prism.js', '/static/highlight.js']));
  });
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  test('a code file renders exactly as the same text named .txt', async ({ page }) => {
    const look = () =>
      page.locator('#file-contents .ln').nth(2).evaluate((line) => ({
        color: getComputedStyle(line).color,
        number: getComputedStyle(line, '::before').content,
      }));
    await page.goto(await share(page, 'plain.txt', RUST));
    const plainMarkup = await preview(page).innerHTML();
    const plainLook = await look();

    await page.goto(await share(page, 'main.rs', RUST));
    expect(await preview(page).getAttribute('data-lang')).toBe('rust');
    expect(await preview(page).innerHTML()).toBe(plainMarkup);
    expect(await preview(page).evaluate((el) => el.textContent)).toBe(RUST);
    expect(await look()).toEqual(plainLook);
    expect(plainLook.number).toBe('counter(line)');
    expect(await highlightCount(page)).toBe(0);
  });
});
