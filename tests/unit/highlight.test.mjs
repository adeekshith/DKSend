// static/highlight.js turns Prism's tokens into ranges over the preview's
// per-line text nodes. These check that mapping against the vendored Prism
// itself, and that the server, the bundle and the stylesheet agree on names.
import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

// static/prism.js as the page runs it: a classic script that defines Prism.
const prismContext = vm.createContext({});
vm.runInContext(read('static/prism.js'), prismContext);
const prism = prismContext.Prism;

// On import the module looks for a preview to colour; here there is none.
globalThis.document = { querySelector: () => null };
const { COLOURS, colourSpans, nodePieces } = await import('../../static/highlight.js');

// The lines of the preview as the server renders them, one text node each.
const lineLengths = (text) => text.split(/(?<=\n)/).filter(Boolean).map((line) => line.length);

// [text, colour] for each coloured span of `code` in `language`.
const coloured = (code, language) =>
  colourSpans(prism.tokenize(code, prism.languages[language])).map(([start, end, colour]) => [
    code.slice(start, end),
    colour,
  ]);

const colourOfText = (code, language, text) =>
  coloured(code, language).find(([span]) => span === text)?.[1];

describe('the grammars', () => {
  // Every name the server can put in data-lang, from its table in
  // src/highlight.rs, must be a grammar the page's bundle defines.
  const serverLanguages = [...read('src/highlight.rs').matchAll(/^\s*\("([a-z]+)", &\[/gm)].map(
    ([, language]) => language,
  );

  it('the server names more than a handful', () => {
    assert.ok(serverLanguages.length >= 20, `found ${serverLanguages}`);
  });

  for (const language of serverLanguages) {
    it(`${language} is in static/prism.js`, () => {
      assert.equal(typeof prism.languages[language], 'object');
    });
  }

  it('Prism stays manual: the page script tag says data-manual', () => {
    assert.match(read('templates/download.html'), /<script src="\/static\/prism\.js[^"]*" data-manual defer>/);
  });
});

describe('colourSpans', () => {
  it('colours keywords, names, strings and comments at their offsets', () => {
    const code = 'fn main() {\n    let s = "hi"; // done\n}\n';
    const spans = coloured(code, 'rust');
    assert.deepEqual(spans.slice(0, 3), [
      ['fn', 'keyword'],
      ['main', 'function'],
      ['()', 'punctuation'],
    ]);
    assert.equal(colourOfText(code, 'rust', 'let'), 'keyword');
    assert.equal(colourOfText(code, 'rust', '"hi"'), 'string');
    assert.equal(colourOfText(code, 'rust', '// done'), 'comment');
  });

  it('keeps a token that spans lines as one span, newlines included', () => {
    const rust = 'x();\n/* one\n   two */\nfn f() {}\n';
    assert.equal(colourOfText(rust, 'rust', '/* one\n   two */'), 'comment');
    const python = 'def f():\n    """First line.\n\n    Last line."""\n';
    assert.equal(colourOfText(python, 'python', '"""First line.\n\n    Last line."""'), 'string');
  });

  it('gives a token without a colour its parent\'s, but leaves interpolated code plain', () => {
    // A diff line is a deleted-sign token holding an uncoloured "line" token
    assert.deepEqual(coloured('-gone\n+new\n', 'diff'), [
      ['-gone\n', 'deleted'],
      ['+new\n', 'inserted'],
    ]);
    const js = 'const s = `a${name}b`;';
    const spans = coloured(js, 'javascript');
    assert.ok(spans.some(([text, colour]) => text === '`a' && colour === 'string'), JSON.stringify(spans));
    assert.ok(spans.some(([text, colour]) => text === '${' && colour === 'punctuation'));
    assert.ok(!spans.some(([text]) => text.includes('name')), 'the interpolated name is plain');
    const python = 'f"total {count!r}"';
    assert.ok(!coloured(python, 'python').some(([text]) => text.includes('count')));
  });

  it('colours by alias when the type has no colour', () => {
    assert.equal(colourOfText('key: value\n', 'yaml', 'key'), 'property');
    assert.equal(colourOfText('ERROR disk full\nWARN low\n', 'log', 'ERROR'), 'deleted');
    assert.equal(colourOfText('ERROR disk full\nWARN low\n', 'log', 'WARN'), 'number');
    assert.equal(colourOfText('println!("x");', 'rust', 'println!'), 'function');
  });

  it('merges touching spans of one colour', () => {
    // Prism gives "(" and ")" as two punctuation tokens
    assert.deepEqual(coloured('f()', 'javascript'), [
      ['f', 'function'],
      ['()', 'punctuation'],
    ]);
  });

  it('gives plain text no span', () => {
    assert.deepEqual(coloured('just words here', 'markdown'), []);
    assert.deepEqual(colourSpans([]), []);
  });

  // Across every grammar: spans are in order, apart, inside the text and
  // named from the palette, whatever Prism nests.
  const SAMPLE = [
    '#!/bin/sh',
    '<div class="a">&amp; <b>x</b></div>',
    '/* block',
    '   comment */ fn f<T>(x: &str) -> Vec<T> { let y = `t${x + 1}`; "s\\"q" }',
    'def g(): return f"{a!r:>3}" + 1.5e3  # note',
    'SELECT a FROM t WHERE b = \'c\'; -- note',
    '[section]\nkey = "value"\n- item: [1, true, null]',
    '@@ -1,2 +1,2 @@\n-old\n+new\n unchanged',
    '2026-12-29 10:00:00 ERROR something failed at /var/log/x.log',
    '',
  ].join('\n');
  const palette = new Set(Object.keys(COLOURS).filter(Boolean));

  for (const language of Object.keys(prism.languages).filter((name) => typeof prism.languages[name] === 'object')) {
    it(`gives well-formed spans for ${language}`, () => {
      let end = 0;
      for (const [start, stop, colour] of colourSpans(prism.tokenize(SAMPLE, prism.languages[language]))) {
        assert.ok(start >= end && stop > start && stop <= SAMPLE.length, `${start}..${stop} after ${end}`);
        assert.ok(palette.has(colour), colour);
        end = stop;
      }
    });
  }
});

describe('nodePieces', () => {
  it('splits a span over several lines into a piece per line', () => {
    const text = 'a\n/* one\ntwo\nthree */ b\n';
    const start = text.indexOf('/*');
    const end = text.indexOf('*/') + 2;
    assert.deepEqual(nodePieces([[start, end, 'comment']], lineLengths(text)), [
      [1, 0, 7, 'comment'],
      [2, 0, 4, 'comment'],
      [3, 0, 8, 'comment'],
    ]);
  });

  it('keeps a span that ends at a line break on its line', () => {
    assert.deepEqual(nodePieces([[0, 3, 'keyword'], [3, 5, 'string']], [3, 2]), [
      [0, 0, 3, 'keyword'],
      [1, 0, 2, 'string'],
    ]);
  });

  it('skips empty text nodes', () => {
    assert.deepEqual(nodePieces([[1, 3, 'string']], [1, 0, 0, 5]), [[3, 0, 2, 'string']]);
  });

  it('gives nothing for no spans', () => {
    assert.deepEqual(nodePieces([], [3, 4]), []);
    assert.deepEqual(nodePieces([], []), []);
  });

  // The page's own structure: one node per line, each keeping its newline,
  // CRLF, tabs and non-ASCII included. Every piece sits inside its line, and
  // the pieces put together give back exactly each span's text.
  it('maps every span of a real file onto the per-line nodes', () => {
    const text = '\n// café 東京 🚀\r\nfn main() {\r\n\t/* a\r\n\t   b */ let s = "x\\ny";\r\n}\r\n';
    const lines = text.split(/(?<=\n)/);
    const spans = colourSpans(prism.tokenize(text, prism.languages.rust));
    const pieces = nodePieces(spans, lines.map((line) => line.length));
    for (const [node, start, end] of pieces) {
      assert.ok(start >= 0 && end > start && end <= lines[node].length, `${node}: ${start}..${end}`);
    }
    const pieceText = pieces.map(([node, start, end]) => lines[node].slice(start, end)).join('');
    const spanText = spans.map(([start, end]) => text.slice(start, end)).join('');
    assert.equal(pieceText, spanText);
    assert.ok(pieces.filter(([, , , colour]) => colour === 'comment').length >= 3, 'two comments, one over two lines');
  });
});

describe('the palette in app.css', () => {
  const css = read('static/app.css').replace(/\/\*[\s\S]*?\*\//g, '');
  const colours = Object.keys(COLOURS).filter(Boolean);

  for (const colour of colours) {
    it(`${colour} has a light-dark token and a ::highlight rule that uses it`, () => {
      assert.match(css, new RegExp(`--tok-${colour}: light-dark\\(#[0-9a-f]{6}, #[0-9a-f]{6}\\);`));
      assert.match(css, new RegExp(`::highlight\\(tok-${colour}\\) \\{ color: var\\(--tok-${colour}\\); \\}`));
    });
  }

  it('has no rule or token for a colour highlight.js never registers', () => {
    const named = new Set([...css.matchAll(/(?:--tok-|::highlight\(tok-)([\w-]+)/g)].map(([, name]) => name));
    assert.deepEqual([...named].sort(), [...colours].sort());
  });
});
