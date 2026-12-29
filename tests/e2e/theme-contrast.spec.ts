import { test, expect, Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { batch, shareBatch } from './collection-helpers';

// The token-level contrast spec lives in tests/unit/contrast.test.mjs. This
// checks the same property one layer out: what the browser actually computes
// after the cascade resolves light-dark(), color-mix(), and every override.
// A token can be correct while a rule still paints the wrong pair.

function channel(value: number): number {
  const c = value / 255;
  return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

// Accepts the "rgb(r, g, b)" / "rgba(r, g, b, a)" that getComputedStyle returns.
function luminance(color: string): number {
  const parts = color.match(/[\d.]+/g);
  if (!parts || parts.length < 3) {
    throw new Error(`could not parse colour: ${color}`);
  }
  const [r, g, b] = parts.slice(0, 3).map(Number);
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
}

function contrast(fg: string, bg: string): number {
  const a = luminance(fg);
  const b = luminance(bg);
  const [hi, lo] = a > b ? [a, b] : [b, a];
  return (hi + 0.05) / (lo + 0.05);
}

async function computed(page: Page, selector: string, prop: string): Promise<string> {
  return page.evaluate(
    ([sel, name]) => getComputedStyle(document.querySelector(sel)!).getPropertyValue(name),
    [selector, prop] as const,
  );
}

// Paints a computed colour to read it back as rgb(): color-mix() computes to
// color(srgb 0..1 …), which luminance() would misread as 0..255 channels.
async function paintedColor(page: Page, selector: string, prop: string, pseudo?: string): Promise<string> {
  return page.evaluate(
    ([sel, name, pseudoElt]) => {
      const value = getComputedStyle(document.querySelector(sel)!, pseudoElt).getPropertyValue(name);
      const ctx = document.createElement('canvas').getContext('2d')!;
      ctx.fillStyle = value;
      ctx.fillRect(0, 0, 1, 1);
      const [r, g, b] = ctx.getImageData(0, 0, 1, 1).data;
      return `rgb(${r}, ${g}, ${b})`;
    },
    [selector, prop, pseudo ?? null] as const,
  );
}

for (const colorScheme of ['light', 'dark'] as const) {
  test.describe(`${colorScheme} mode`, () => {
    test.use({ colorScheme });

    test('the submit button label is readable against its fill', async ({ page }) => {
      await page.goto('/');
      const button = 'button[type="submit"]';
      const fg = await computed(page, button, 'color');
      const bg = await computed(page, button, 'background-color');
      const ratio = contrast(fg, bg);
      expect(
        ratio,
        `${colorScheme}: submit label ${fg} on ${bg} is ${ratio.toFixed(2)}:1`,
      ).toBeGreaterThanOrEqual(4.5);
    });

    // The reported bug: dark-mode hover lightened the fill toward the white
    // label, dropping contrast from 2.41:1 to 1.87:1.
    test('hovering the submit button does not reduce contrast', async ({ page }) => {
      await page.goto('/');
      const button = page.locator('button[type="submit"]');
      const restFg = await computed(page, 'button[type="submit"]', 'color');
      const restBg = await computed(page, 'button[type="submit"]', 'background-color');
      const rest = contrast(restFg, restBg);

      await button.hover();
      const hoverFg = await computed(page, 'button[type="submit"]', 'color');
      const hoverBg = await computed(page, 'button[type="submit"]', 'background-color');
      const hover = contrast(hoverFg, hoverBg);

      expect(
        hover,
        `${colorScheme}: hover moved ${rest.toFixed(2)}:1 -> ${hover.toFixed(2)}:1 ` +
          `(${hoverFg} on ${hoverBg})`,
      ).toBeGreaterThanOrEqual(4.5);
      expect(hover).toBeGreaterThanOrEqual(rest - 0.01);
    });

    test('the selected mode tab is readable', async ({ page }) => {
      await page.goto('/');
      const tab = '.mode-tab[aria-pressed="true"]';
      const fg = await computed(page, tab, 'color');
      const bg = await computed(page, tab, 'background-color');
      const ratio = contrast(fg, bg);
      expect(
        ratio,
        `${colorScheme}: selected tab ${fg} on ${bg} is ${ratio.toFixed(2)}:1`,
      ).toBeGreaterThanOrEqual(4.5);
    });

    test('the text preview, its toolbar, Wrap on and off, Copy, and the share section are readable', async ({ page }) => {
      const text = Array.from({ length: 200 }, (_, i) => `line ${i + 1}\n`).join('');
      const upload = await page.request.put('/?name=contrast.txt', { data: text });
      await page.goto((await upload.json()).download_page_url);
      await expect(page.locator('[data-expand]')).toBeVisible();
      const surface = await paintedColor(page, '.content-block', 'background-color');
      const card = await paintedColor(page, '.download-card', 'background-color');
      const curlBlock = await paintedColor(page, '.code', 'background-color');
      const wrap = '[data-wrap-toggle]';
      const wrapColors = async () =>
        [await paintedColor(page, wrap, 'color'), await paintedColor(page, wrap, 'background-color')];
      // [what, text colour, the background it sits on]
      const pairs = [
        ['preview text', await paintedColor(page, '#file-contents', 'color'), surface],
        ['line numbers', await paintedColor(page, '#file-contents .ln', 'color', '::before'), surface],
        ['toolbar line count', await paintedColor(page, '.content-block > .content-head > span', 'color'), surface],
        ['Wrap button, on', ...(await wrapColors())],
        [
          'toolbar Copy',
          await paintedColor(page, '.content-head [data-copy-from="#file-contents"]', 'color'),
          await paintedColor(page, '.content-head [data-copy-from="#file-contents"]', 'background-color'),
        ],
        ['Show all', await paintedColor(page, '[data-expand]', 'color'), surface],
        ['share summary', await paintedColor(page, '.share > summary', 'color'), card],
        ['share summary hint', await paintedColor(page, '.share .hint', 'color'), card],
        ['curl label', await paintedColor(page, '.code .content-head > span', 'color'), curlBlock],
      ];
      await page.locator(wrap).click();
      await page.mouse.move(0, 0);
      await expect(page.locator(wrap)).toHaveAttribute('aria-pressed', 'false');
      pairs.push(['Wrap button, off', ...(await wrapColors())]);
      for (const [what, fg, bg] of pairs) {
        const ratio = contrast(fg, bg);
        expect(ratio, `${colorScheme}: ${what} ${fg} on ${bg} is ${ratio.toFixed(2)}:1`)
          .toBeGreaterThanOrEqual(4.5);
      }
      if (colorScheme === 'light') {
        expect(luminance(surface), `a light page should not get a dark block: ${surface}`).toBeGreaterThan(0.8);
      }
    });

    // Every --tok-* token and ::highlight() rule in the stylesheet, so a colour
    // this sample does not produce is checked too. The colour read back from
    // each ::highlight() must be its token's: that is what gets painted.
    test('every syntax colour is readable on the text preview', async ({ page }) => {
      const upload = await page.request.put('/?name=contrast.rs', { data: 'fn main() { let s = "x"; } // c\n' });
      await page.goto((await upload.json()).download_page_url);
      await expect.poll(() => page.evaluate(() => CSS.highlights.size)).toBeGreaterThan(0);
      const { tokens, rules } = await page.evaluate(() => {
        const tokens: string[] = [];
        const rules: string[] = [];
        const walk = (list: CSSRuleList) => {
          for (const rule of Array.from(list)) {
            if (rule instanceof CSSGroupingRule) walk(rule.cssRules);
            if (!(rule instanceof CSSStyleRule)) continue;
            const highlight = rule.selectorText.match(/^::highlight\((.+)\)$/);
            if (highlight) rules.push(highlight[1]);
            tokens.push(...Array.from(rule.style).filter((name) => name.startsWith('--tok-')));
          }
        };
        for (const sheet of Array.from(document.styleSheets)) walk(sheet.cssRules);
        return { tokens, rules };
      });
      expect(tokens.length).toBeGreaterThanOrEqual(8);
      expect(rules.map((name) => `--${name}`).sort()).toEqual([...tokens].sort());

      const surface = await paintedColor(page, '.content-block', 'background-color');
      const ink = await paintedColor(page, '#file-contents', 'color');
      await page.evaluate(() => {
        const probe = document.createElement('span');
        probe.id = 'token-probe';
        document.querySelector('.content-block')!.append(probe);
      });
      for (const name of rules) {
        await page.evaluate((token) => {
          document.getElementById('token-probe')!.style.color = `var(${token})`;
        }, `--${name}`);
        const token = await paintedColor(page, '#token-probe', 'color');
        const painted = await paintedColor(page, '#file-contents .ln', 'color', `::highlight(${name})`);
        expect(painted, `${colorScheme}: ::highlight(${name}) paints var(--${name})`).toBe(token);
        expect(painted, `${name} differs from the plain text`).not.toBe(ink);
        const ratio = contrast(painted, surface);
        expect(ratio, `${colorScheme}: ${name} ${painted} on ${surface} is ${ratio.toFixed(2)}:1`)
          .toBeGreaterThanOrEqual(4.5);
      }
    });

    // An image over the 25 MB preview cap, named .pdf, has all four on one page
    test('the kind label, the name warning, the preview note and Open in browser are readable', async ({ page }) => {
      const png = readFileSync(join(__dirname, 'fixtures', 'media', 'clip.png'));
      const overCap = Buffer.concat([png, Buffer.alloc(25 * 1024 * 1024 + 1 - png.length)]);
      const upload = await page.request.put('/?name=contrast.pdf', { data: overCap });
      await page.goto((await upload.json()).download_page_url);
      await expect(page.locator('.file-meta .notice-warn')).toBeVisible();
      const card = await paintedColor(page, '.download-card', 'background-color');
      const openButton = '.file-head .actions .btn-secondary';
      const pairs = [
        ['kind label', await paintedColor(page, '.file-meta .meta-fact', 'color'), card],
        ['name warning', await paintedColor(page, '.file-meta .notice-warn', 'color'), card],
        ['preview note', await paintedColor(page, '.file-meta p:last-child', 'color'), card],
        [
          'Open in browser',
          await paintedColor(page, openButton, 'color'),
          await paintedColor(page, openButton, 'background-color'),
        ],
      ];
      for (const [what, fg, bg] of pairs) {
        const ratio = contrast(fg, bg);
        expect(ratio, `${colorScheme}: ${what} ${fg} on ${bg} is ${ratio.toFixed(2)}:1`)
          .toBeGreaterThanOrEqual(4.5);
      }
    });

    test('the collection page, its tiles and Download all are readable', async ({ page }) => {
      const created = await shareBatch(page.request, batch(3, { images: 1 }));
      await page.goto(created.page_url);
      const card = await paintedColor(page, '.download-card', 'background-color');
      const face = await paintedColor(page, '.tile-kind', 'background-color');
      const download = '.file-head .btn-primary';
      const pairs = [
        ['heading', await paintedColor(page, '.file-meta h2', 'color'), card],
        ['meta line', await paintedColor(page, '.file-meta p', 'color'), card],
        ['tile name', await paintedColor(page, '.tile-name', 'color'), card],
        ['tile size', await paintedColor(page, '.tile-size', 'color'), card],
        ['tile kind', await paintedColor(page, '.tile-kind', 'color'), face],
        ['Download all', await paintedColor(page, download, 'color'), await paintedColor(page, download, 'background-color')],
      ];
      for (const [what, fg, bg] of pairs) {
        const ratio = contrast(fg, bg);
        expect(ratio, `${colorScheme}: ${what} ${fg} on ${bg} is ${ratio.toFixed(2)}:1`).toBeGreaterThanOrEqual(4.5);
      }
    });

    test('the one-link option and its result card are readable', async ({ page }) => {
      await page.goto('/');
      await page.locator('#file').setInputFiles(batch(2, { images: 0 }));
      const card = await paintedColor(page, '.card', 'background-color');
      const pairs = [['one-link option', await paintedColor(page, '.check-row', 'color'), card]];
      await page.click('button[type="submit"]');
      await page.locator('.file-results summary').click();
      const panel = await paintedColor(page, '.result', 'background-color');
      pairs.push(
        ['Delete all label', await paintedColor(page, '.file-card .row-label', 'color'), panel],
        ['Delete all note', await paintedColor(page, '.result-note', 'color'), panel],
        ['file list summary', await paintedColor(page, '.file-results summary', 'color'), panel],
        ['file link', await paintedColor(page, '.file-results a', 'color'), panel],
        ['file size', await paintedColor(page, '.file-results .file-size', 'color'), panel],
        ['file Delete link', await paintedColor(page, '.file-results a.file-delete', 'color'), panel],
      );
      for (const [what, fg, bg] of pairs) {
        const ratio = contrast(fg, bg);
        expect(ratio, `${colorScheme}: ${what} ${fg} on ${bg} is ${ratio.toFixed(2)}:1`).toBeGreaterThanOrEqual(4.5);
      }
    });

    test('body text is readable on the page background', async ({ page }) => {
      await page.goto('/');
      const fg = await computed(page, 'body', 'color');
      const bg = await computed(page, 'body', 'background-color');
      const ratio = contrast(fg, bg);
      expect(ratio, `${colorScheme}: body ${fg} on ${bg}`).toBeGreaterThanOrEqual(4.5);
    });
  });
}
