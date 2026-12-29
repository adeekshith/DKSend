// Tokenizes the text preview for static/highlight.js, off the page's main
// thread: Prism's tokenizer takes super-linear time on some inputs, so a
// crafted file could otherwise freeze the page. The page gives up on this
// worker after a time budget.

// Prism answers messages itself inside a worker unless told not to.
self.Prism = { disableWorkerMessageHandler: true };
importScripts(`prism.js${self.location.search}`);

// The palette, each colour with the Prism token types and aliases it paints.
// Code inside a string's interpolation is not string, so that one is plain.
const COLOURS = {
  comment: ['comment', 'prolog', 'doctype', 'cdata', 'shebang'],
  keyword: ['keyword', 'atrule', 'rule', 'important', 'coord'],
  string: ['string', 'char', 'template-string', 'regex', 'url', 'attr-value', 'code'],
  number: ['number', 'boolean', 'constant', 'symbol', 'null', 'entity', 'warning'],
  function: ['function', 'macro', 'decorator', 'target'],
  type: ['class-name', 'builtin', 'namespace', 'attr-name', 'selector'],
  property: ['property', 'key', 'tag', 'variable', 'environment'],
  punctuation: ['punctuation', 'operator'],
  inserted: ['inserted'],
  deleted: ['deleted', 'error'],
  '': ['interpolation'],
};

const PALETTE = Object.keys(COLOURS);

const COLOUR_OF = new Map(
  Object.entries(COLOURS).flatMap(([colour, names]) => names.map((name) => [name, colour])),
);

// A token's own colour, by its type and then its aliases; undefined if none.
const colourOf = (token) =>
  [token.type, ...[token.alias ?? []].flat()]
    .map((name) => COLOUR_OF.get(name))
    .find((colour) => colour !== undefined);

// Prism's token tree as [start, end, colour] spans of the text, in order. A
// token with no colour of its own takes its parent's, plain text gets no span,
// and touching spans of one colour merge.
const colourSpans = (tokens) => {
  const spans = [];
  let offset = 0;
  const visit = (content, colour) => {
    if (Array.isArray(content)) {
      content.forEach((part) => visit(part, colour));
      return;
    }
    if (typeof content !== 'string') {
      visit(content.content, colourOf(content) ?? colour);
      return;
    }
    const start = offset;
    offset += content.length;
    if (!colour) {
      return;
    }
    const last = spans.at(-1);
    if (last?.[1] === start && last[2] === colour) {
      last[1] = offset;
    } else {
      spans.push([start, offset, colour]);
    }
  };
  visit(tokens, '');
  return spans;
};

// Answers { text, language } with the spans as flat [start, end, index into
// colours] triples, in a buffer handed over rather than copied, so tens of
// thousands of them cost the page next to nothing to receive.
self.addEventListener('message', ({ data: { text, language } }) => {
  const grammar = Prism.languages[language];
  const spans = grammar ? colourSpans(Prism.tokenize(text, grammar)) : [];
  const packed = new Uint32Array(spans.length * 3);
  spans.forEach(([start, end, colour], i) => packed.set([start, end, PALETTE.indexOf(colour)], i * 3));
  self.postMessage({ colours: PALETTE, spans: packed }, [packed.buffer]);
});
