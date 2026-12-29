// Colours the text preview in the browser, so the server still sends plain
// text. A worker (static/highlight-worker.js) tokenizes the preview's text
// with Prism, and each token becomes a range over the text nodes already on
// the page, registered with the CSS Custom Highlight API and painted by
// ::highlight(tok-…) in app.css. The DOM never changes, so Copy, selection
// and the line spans work as without it, and a browser without the API shows
// plain text.

// Prism takes super-linear time on some inputs, so a crafted file could keep
// the worker busy for minutes; past this the text just stays plain.
const TOKENIZE_BUDGET_MS = 2000;

// Ranges are made on the page in slices this long, so input waits no longer.
const SLICE_MS = 8;

// Ranges in one long text node make every later click slow: WebKit's cost
// grows with the node's length times its ranges (a 25 KB line with 1,000 of
// them took 8.7 s to unwrap), Chromium's with the ranges squared (32,000 in
// one line, 5 s per click). So a node gets at most this budget over its
// length: 300 ranges on a 100-character line, none on a 99 KB one. The rest
// of the node stays plain.
const RANGE_BUDGET_PER_NODE = 30_000;

// Cuts flat [start, end, colour, …] spans where text nodes meet, so each
// range stays inside one line's node: yields [node index, start, end,
// colour], with offsets into that node, and at most rangeBudget / its length
// per node.
export function* nodePieces(spans, nodeLengths, rangeBudget) {
  let node = 0;
  let nodeStart = 0;
  let inNode = 0;
  for (let i = 0; i < spans.length; i += 3) {
    const end = spans[i + 1];
    const colour = spans[i + 2];
    for (let from = spans[i]; from < end; ) {
      while (nodeStart + nodeLengths[node] <= from) {
        nodeStart += nodeLengths[node];
        node += 1;
        inNode = 0;
      }
      const to = Math.min(end, nodeStart + nodeLengths[node]);
      if ((inNode + 1) * nodeLengths[node] <= rangeBudget) {
        inNode += 1;
        yield [node, from - nodeStart, to - nodeStart, colour];
      }
      from = to;
    }
  }
}

const textNodes = (root) => {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const nodes = [];
  while (walker.nextNode()) {
    nodes.push(walker.currentNode);
  }
  return nodes;
};

// The worker's { colours, spans }, or null if it fails or overruns the budget.
const tokenize = (text, language) =>
  new Promise((resolve) => {
    const version = new URL(import.meta.url).search;
    const worker = new Worker(new URL(`highlight-worker.js${version}`, import.meta.url));
    const finish = (result) => {
      clearTimeout(timer);
      worker.terminate();
      resolve(result);
    };
    const timer = setTimeout(() => finish(null), TOKENIZE_BUDGET_MS);
    worker.onmessage = ({ data }) => finish(data);
    worker.onerror = () => finish(null);
    worker.postMessage({ text, language });
  });

const nextTask = () => new Promise((resolve) => setTimeout(resolve));

// Registered once, all filled: Chromium rebuilds every highlight's markers
// whenever one changes, so filling registered ones slice by slice took seconds.
const register = async (nodes, { colours, spans }) => {
  const highlights = colours.map((colour) => colour && new Highlight());
  const nodeLengths = nodes.map((node) => node.length);
  let sliceStart = performance.now();
  for (const [index, startOffset, endOffset, colour] of nodePieces(spans, nodeLengths, RANGE_BUDGET_PER_NODE)) {
    const node = nodes[index];
    // Static: the text never changes, so live ranges would only cost upkeep.
    highlights[colour].add(new StaticRange({ startContainer: node, startOffset, endContainer: node, endOffset }));
    if (performance.now() - sliceStart > SLICE_MS) {
      await nextTask();
      sliceStart = performance.now();
    }
  }
  colours.forEach((colour, i) => colour && CSS.highlights.set(`tok-${colour}`, highlights[i]));
};

const preview = document.querySelector('#file-contents[data-lang]');
if (preview && CSS.highlights) {
  const nodes = textNodes(preview);
  tokenize(nodes.map((node) => node.data).join(''), preview.dataset.lang).then(
    (result) => result && register(nodes, result),
  );
}
