// Colours the text preview in the browser, so the server still sends plain
// text. Prism (static/prism.js) tokenizes the preview's text, and each token
// becomes a range over the text nodes already on the page, registered with the
// CSS Custom Highlight API and painted by ::highlight(tok-…) in app.css. The
// DOM never changes, so Copy, selection and the line spans work as without
// it, and a browser without the API shows plain text.

// The palette, each colour with the Prism token types and aliases it paints.
// Code inside a string's interpolation is not string, so that one is plain.
export const COLOURS = {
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
export const colourSpans = (tokens) => {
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

// Cuts spans where text nodes meet, so each range stays inside one line's
// node: [node index, start, end, colour], with offsets into that node.
export const nodePieces = (spans, nodeLengths) => {
  const pieces = [];
  let node = 0;
  let nodeStart = 0;
  for (const [start, end, colour] of spans) {
    for (let from = start; from < end; ) {
      while (nodeStart + nodeLengths[node] <= from) {
        nodeStart += nodeLengths[node];
        node += 1;
      }
      const to = Math.min(end, nodeStart + nodeLengths[node]);
      pieces.push([node, from - nodeStart, to - nodeStart, colour]);
      from = to;
    }
  }
  return pieces;
};

const textNodes = (root) => {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const nodes = [];
  while (walker.nextNode()) {
    nodes.push(walker.currentNode);
  }
  return nodes;
};

const highlight = (preview, prism, grammar) => {
  const nodes = textNodes(preview);
  const tokens = prism.tokenize(nodes.map((node) => node.data).join(''), grammar);
  const pieces = nodePieces(colourSpans(tokens), nodes.map((node) => node.length));
  const highlights = new Map();
  for (const [index, startOffset, endOffset, colour] of pieces) {
    if (!highlights.has(colour)) {
      highlights.set(colour, new Highlight());
    }
    const node = nodes[index];
    // Static: the text never changes, so live ranges would only cost upkeep.
    highlights.get(colour).add(new StaticRange({ startContainer: node, startOffset, endContainer: node, endOffset }));
  }
  for (const [colour, ranges] of highlights) {
    CSS.highlights.set(`tok-${colour}`, ranges);
  }
};

const preview = document.querySelector('#file-contents[data-lang]');
const prism = preview && window.Prism;
const grammar = prism?.languages[preview.dataset.lang];
if (grammar && CSS.highlights) {
  // After the next paint, so tokenizing never holds up the first one.
  requestAnimationFrame(() => setTimeout(() => highlight(preview, prism, grammar)));
}
