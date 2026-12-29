// static/highlight-worker.js turns Prism's tokens into coloured spans, and
// static/highlight.js cuts them into ranges over the preview's per-line text
// nodes. These check both against the vendored Prism itself, and that the
// server, the bundle and the stylesheet agree on names.
import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

// static/highlight-worker.js as a browser runs it: a classic script in a
// worker's global scope, where importScripts runs static/prism.js.
class WorkerGlobalScope {}
const imported = [];
const listeners = [];
const posted = [];
const worker = Object.assign(Object.create(WorkerGlobalScope.prototype), {
  WorkerGlobalScope,
  location: { search: '?v=test' },
  addEventListener: (type, listener) => listeners.push([type, listener]),
  postMessage: (data, transfer) => posted.push({ data, transfer }),
  importScripts: (url) => {
    imported.push(url);
    vm.runInContext(read(`static/${url.split('?')[0]}`), worker);
  },
});
worker.self = worker;
vm.createContext(worker);
vm.runInContext(read('static/highlight-worker.js'), worker);
const prism = worker.Prism;
const { COLOURS, colourSpans } = vm.runInContext('({ COLOURS, colourSpans })', worker);

// What the worker posts back for one message from the page.
const answer = (text, language) => {
  posted.length = 0;
  for (const [type, listener] of listeners.filter(([type]) => type === 'message')) {
    listener({ data: { text, language } });
  }
  assert.equal(posted.length, 1, 'one answer per message');
  return posted[0];
};

// On import the page module looks for a preview to colour; here there is none.
globalThis.document = { querySelector: () => null };
const { nodePieces } = await import('../../static/highlight.js');
const pieces = (spans, nodeLengths, rangeBudget = Infinity) => [...nodePieces(spans, nodeLengths, rangeBudget)];

// The lines of the preview as the server renders them, one text node each.
const lineLengths = (text) => text.split(/(?<=\n)/).filter(Boolean).map((line) => line.length);

// [text, colour] for each coloured span of `code` in `language`.
const coloured = (code, language) =>
  Array.from(colourSpans(prism.tokenize(code, prism.languages[language])), ([start, end, colour]) => [
    code.slice(start, end),
    colour,
  ]);

const colourOfText = (code, language, text) =>
  coloured(code, language).find(([span]) => span === text)?.[1];

describe('the grammars', () => {
  // Every name the server can put in data-lang, from its table in
  // src/highlight.rs, must be a grammar the worker's bundle defines.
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
});

describe('the worker', () => {
  it('loads the prism.js of its own version', () => {
    assert.deepEqual(imported, ['prism.js?v=test']);
  });

  it("keeps Prism from answering messages with its own handler", () => {
    assert.equal(listeners.filter(([type]) => type === 'message').length, 1);
  });

  it('answers with [start, end, colour] triples in a buffer it hands over', () => {
    const code = '/* one\ntwo */\nfn main() { let s = "hi"; }\n';
    const { data, transfer } = answer(code, 'rust');
    assert.equal(Object.prototype.toString.call(data.spans), '[object Uint32Array]');
    assert.ok(transfer.length === 1 && transfer[0] === data.spans.buffer, 'the buffer is transferred');
    const triples = [];
    for (let i = 0; i < data.spans.length; i += 3) {
      triples.push([code.slice(data.spans[i], data.spans[i + 1]), data.colours[data.spans[i + 2]]]);
    }
    assert.deepEqual(triples, coloured(code, 'rust'));
    assert.deepEqual(triples.slice(0, 2), [
      ['/* one\ntwo */', 'comment'],
      ['fn', 'keyword'],
    ]);
  });

  it('answers a grammar it does not have with no spans', () => {
    assert.equal(answer('fn main() {}', 'cobol').data.spans.length, 0);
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
    assert.equal(colourSpans([]).length, 0);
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
    assert.deepEqual(pieces([start, end, 'comment'], lineLengths(text)), [
      [1, 0, 7, 'comment'],
      [2, 0, 4, 'comment'],
      [3, 0, 8, 'comment'],
    ]);
  });

  it('keeps a span that ends at a line break on its line', () => {
    assert.deepEqual(pieces([0, 3, 'keyword', 3, 5, 'string'], [3, 2]), [
      [0, 0, 3, 'keyword'],
      [1, 0, 2, 'string'],
    ]);
  });

  it('skips empty text nodes', () => {
    assert.deepEqual(pieces([1, 3, 'string'], [1, 0, 0, 5]), [[3, 0, 2, 'string']]);
  });

  it('gives a node at most rangeBudget / its length pieces, counting a span cut across lines in each', () => {
    const spans = [0, 1, 'a', 1, 2, 'b', 2, 5, 'c', 5, 6, 'd', 6, 7, 'e'];
    assert.deepEqual(pieces(spans, [3, 4], 8), [
      [0, 0, 1, 'a'],
      [0, 1, 2, 'b'],
      [1, 0, 2, 'c'],
      [1, 2, 3, 'd'],
    ]);
    assert.equal(pieces(spans, [3, 4], 2).length, 0, 'no node is short enough for one');
  });

  it('keeps every piece on a short line, and the first few on a long one', () => {
    const spans = Array.from({ length: 12 }, (_, i) => [i, i + 1, 'x']).flat();
    const result = pieces(spans, [4, 8], 32);
    assert.equal(result.filter(([node]) => node === 0).length, 4, 'all 4 on the 4-character line');
    assert.deepEqual(
      result.filter(([node]) => node === 1).map(([, start]) => start),
      [0, 1, 2, 3],
      'the first 4 of 8 on the 8-character line',
    );
  });

  it('gives nothing for no spans', () => {
    assert.deepEqual(pieces([], [3, 4]), []);
    assert.deepEqual(pieces(new Uint32Array(0), []), []);
  });

  // The page's own structure: one node per line, each keeping its newline,
  // CRLF, tabs and non-ASCII included, fed the worker's own answer. Every
  // piece sits inside its line, and the pieces put together give back
  // exactly each span's text.
  it("maps the worker's spans for a real file onto the per-line nodes", () => {
    const text = '\n// café 東京 🚀\r\nfn main() {\r\n\t/* a\r\n\t   b */ let s = "x\\ny";\r\n}\r\n';
    const lines = text.split(/(?<=\n)/);
    const { colours, spans } = answer(text, 'rust').data;
    const result = pieces(spans, lines.map((line) => line.length));
    for (const [node, start, end] of result) {
      assert.ok(start >= 0 && end > start && end <= lines[node].length, `${node}: ${start}..${end}`);
    }
    const pieceText = result.map(([node, start, end]) => lines[node].slice(start, end)).join('');
    const spanText = coloured(text, 'rust').map(([span]) => span).join('');
    assert.equal(pieceText, spanText);
    const comments = result.filter(([, , , colour]) => colours[colour] === 'comment');
    assert.ok(comments.length >= 3, 'two comments, one over two lines');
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

  it('has no rule or token for a colour the worker never names', () => {
    const named = new Set([...css.matchAll(/(?:--tok-|::highlight\(tok-)([\w-]+)/g)].map(([, name]) => name));
    assert.deepEqual([...named].sort(), [...colours].sort());
  });
});
