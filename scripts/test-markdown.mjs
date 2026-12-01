#!/usr/bin/env node
// Check src/markdown.js against a tiny mock DOM, without Servo.
//
// The renderer is a self-contained function expression, so the file can be
// loaded here as-is. The mock covers only what the renderer touches: element
// and text nodes, attributes, computed display/visibility, child lists and
// the two selectors it quotes (pre > code, table > tr).
//
// Usage: node scripts/test-markdown.mjs

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import assert from 'node:assert/strict';

const here = dirname(fileURLToPath(import.meta.url));
const source = readFileSync(join(here, '..', 'src', 'markdown.js'), 'utf8');

function parseStyle(value) {
  const style = {};
  for (const part of (value || '').split(';')) {
    const at = part.indexOf(':');
    if (at < 0) continue;
    style[part.slice(0, at).trim()] = part.slice(at + 1).trim();
  }
  return style;
}

function text(value) {
  return { nodeType: 3, nodeValue: value, parentElement: null, parentNode: null };
}

function el(tag, attrs = {}, kids = []) {
  const node = {
    nodeType: 1,
    tagName: tag.toUpperCase(),
    _attrs: attrs,
    _style: parseStyle(attrs.style),
    childNodes: [],
    parentElement: null,
    parentNode: null,
    getAttribute: (key) => (key in attrs ? attrs[key] : null),
    hasAttribute: (key) => key in attrs,
    get children() {
      return this.childNodes.filter((child) => child.nodeType === 1);
    },
    querySelector: (selector) => node.querySelectorAll(selector)[0] || null,
    querySelectorAll: (selector) => {
      const match = /^([a-z0-9]+)(?:\s*>\s*([a-z0-9]+))?$/i.exec(selector.trim());
      assert.ok(match, `mock DOM cannot handle selector ${selector}`);
      const tag = match[1].toLowerCase();
      const child = match[2] && match[2].toLowerCase();
      const found = [];
      const visit = (parent) => {
        for (const candidate of parent.childNodes) {
          if (candidate.nodeType !== 1) continue;
          if (candidate.tagName.toLowerCase() === tag) {
            if (!child) found.push(candidate);
            else {
              for (const descendant of candidate.childNodes) {
                if (descendant.nodeType === 1 && descendant.tagName.toLowerCase() === child) {
                  found.push(descendant);
                }
              }
            }
          }
          visit(candidate);
        }
      };
      visit(node);
      return found;
    },
  };
  for (const kid of kids) {
    // Children of body have body as their parent, as in a browser; only the
    // root of the tree has a null parentElement.
    kid.parentElement = node;
    kid.parentNode = node;
    node.childNodes.push(kid);
  }
  return node;
}

const body = (...kids) => el('body', {}, kids);

globalThis.document = { baseURI: 'https://example.com/dir/page' };
globalThis.getComputedStyle = (node) => {
  // visibility is inherited: the nearest element that sets it decides, as in
  // a browser. display is not inherited, so it is read from the node alone.
  let visibility = 'visible';
  for (let n = node; n; n = n.parentElement) {
    if (n._style && n._style.visibility) {
      visibility = n._style.visibility;
      break;
    }
  }
  return {
    display: node._style.display || 'block',
    visibility,
  };
};

const renderMarkdown = new Function(`return ${source}`)();

let failures = 0;
function check(name, actual, expected) {
  try {
    assert.equal(actual, expected);
    console.log(`ok   ${name}`);
  } catch (_) {
    failures += 1;
    console.error(`FAIL ${name}\n  expected: ${JSON.stringify(expected)}\n  actual:   ${JSON.stringify(actual)}`);
  }
}
function checkIncludes(name, actual, expected) {
  try {
    assert.ok(actual.includes(expected), `missing ${JSON.stringify(expected)}`);
    console.log(`ok   ${name}`);
  } catch (_) {
    failures += 1;
    console.error(`FAIL ${name}\n  missing:  ${JSON.stringify(expected)}\n  actual:   ${JSON.stringify(actual)}`);
  }
}

// A <br> must stay a hard break even after trailing whitespace on the line is
// trimmed, as normalize_markdown does before returning the page text.
const hardBreak = renderMarkdown(body(el('p', {}, [text('first'), el('br'), text('second')])));
check('br emits backslash + newline', hardBreak, '\n\nfirst\\\nsecond\n\n');
const trimmed = hardBreak
  .split('\n')
  .map((line) => line.replace(/[ \t]+$/, ''))
  .join('\n');
checkIncludes('br survives trailing-whitespace trim', trimmed, 'first\\\nsecond');

check(
  'br in a blockquote keeps the break',
  renderMarkdown(body(el('blockquote', {}, [text('a'), el('br'), text('b')]))),
  '\n\n> a\\\n> b\n\n',
);
check(
  'br in a list item keeps the break',
  renderMarkdown(body(el('ul', {}, [el('li', {}, [text('a'), el('br'), text('b')])]))),
  '\n- a\\\n  b\n\n',
);
check(
  'br in a table cell becomes a space, not a stray backslash',
  renderMarkdown(
    body(el('table', {}, [el('tr', {}, [el('td', {}, [text('a'), el('br'), text('b')])])])),
  ),
  '\n\n| a b |\n| --- |\n\n',
);
check(
  'trailing br in a table cell is dropped, not a stray backslash',
  renderMarkdown(body(el('table', {}, [el('tr', {}, [el('td', {}, [text('a'), el('br')])])]))),
  '\n\n| a |\n| --- |\n\n',
);

check('uneven table pads rows and delimiter',
  renderMarkdown(body(el('table', {}, [
    el('tr', {}, [el('td', { colspan: '2' }, [text('Summary')])]),
    el('tr', {}, [el('td', {}, [text('A')]), el('td', {}, [text('B')])]),
    el('tr', {}, [el('td', {}, [text('End')])]),
  ]))), '\n\n| Summary |  |\n| --- | --- |\n| A | B |\n| End |  |\n\n');
check('colspan sets width with a single-cell body',
  renderMarkdown(body(el('table', {}, [
    el('tr', {}, [el('td', { colspan: '2' }, [text('Summary')])]),
    el('tr', {}, [el('td', {}, [text('A')])]),
  ]))), '\n\n| Summary |  |\n| --- | --- |\n| A |  |\n\n');
check('empty table', renderMarkdown(body(el('table'))), '');
check('equal-width table', renderMarkdown(body(el('table', {}, [
  el('tr', {}, [el('th', {}, [text('H')]), el('th', {}, [text('I')])]),
  el('tr', {}, [el('td', {}, [text('A')]), el('td', {}, [text('B')])]),
]))), '\n\n| H | I |\n| --- | --- |\n| A | B |\n\n');
check('hidden rows do not affect table width', renderMarkdown(body(el('table', {}, [
  el('tr', { hidden: '' }, [el('td', { colspan: '3' }, [text('Hidden')])]),
  el('tr', {}, [el('td', {}, [text('Visible')])]),
]))), '\n\n| Visible |\n| --- |\n\n');
check('consecutive terminal breaks', renderMarkdown(body(el('p', {}, [text('first'), el('br'), el('br')]))), '\n\nfirst\n\n');
check('consecutive interior breaks', renderMarkdown(body(el('p', {}, [text('a'), el('br'), el('br'), text('b')]))), '\n\na\\\n\\\nb\n\n');
check('literal backslash before terminal break', renderMarkdown(body(el('p', {}, [text('foo\\'), el('br')]))), '\n\nfoo\\\\\n\n');
check('literal backslash in nested block', renderMarkdown(body(el('div', {}, [el('p', {}, [text('foo\\')])]))), '\n\nfoo\\\\\n\n');
check('terminal break before empty child block', renderMarkdown(body(el('div', {}, [text('foo'), el('br'), el('div')]))), '\n\nfoo\n\n');
check('literal backslash before break and empty child block', renderMarkdown(body(el('div', {}, [text('foo\\'), el('br'), el('div')]))), '\n\nfoo\\\\\n\n');
check('literal backslash before break in nested quote', renderMarkdown(body(el('blockquote', {}, [el('p', {}, [text('foo\\'), el('br')])]))), '\n\n> foo\\\\\n\n');
check('inline elements in definition lists', renderMarkdown(body(el('dl', {}, [
  el('dt', {}, [text('A '), el('strong', {}, [text('term')])]),
  el('dd', {}, [text('A '), el('em', {}, [text('definition')])]),
]))), '\n\nA **term**\n\n\n\nA *definition*\n\n');
for (const [tag, suffix] of [['p', ''], ['p', '  '], ['h1', ''], ['blockquote', ''], ['div', '']]) {
  const prefix = tag === 'h1' ? '# ' : tag === 'blockquote' ? '> ' : '';
  check(`terminal br in ${tag} ${JSON.stringify(suffix)}`,
    renderMarkdown(body(el(tag, {}, [text('first'), el('br'), text(suffix)]))),
    `\n\n${prefix}first\n\n`);
}
check('terminal br in list item', renderMarkdown(body(el('ul', {}, [el('li', {}, [text('item'), el('br')])]))), '\n- item\n\n');
check('literal backslash is preserved', renderMarkdown(body(el('p', {}, [text('foo\\')]))), '\n\nfoo\\\\\n\n');
check('definition list separates terms', renderMarkdown(body(el('dl', {}, [el('dt', {}, [text('Term')]), el('dd', {}, [text('Definition')])]))), '\n\nTerm\n\n\n\nDefinition\n\n');

// Ordered lists take start="0" as zero; missing, negative or non-numeric
// values keep the CommonMark default of one.
const list = (...kids) => body(el('ol', {}, kids));
const zero = renderMarkdown(
  list(el('li', {}, [text('zero')]), el('li', {}, [text('one')]), el('li', {}, [text('two')])),
);
checkIncludes('ol without start numbers from 1', zero, '1. zero\n2. one\n3. two');

const fromZero = renderMarkdown(
  body(
    el(
      'ol',
      { start: '0' },
      [el('li', {}, [text('zero')]), el('li', {}, [text('one')])],
    ),
  ),
);
checkIncludes('ol start="0" numbers items from 0', fromZero, '0. zero\n1. one');

for (const [start, label] of [
  ['-2', 'a negative start'],
  ['abc', 'a non-numeric start'],
  ['', 'an empty start'],
]) {
  const rendered = renderMarkdown(
    body(el('ol', { start }, [el('li', {}, [text('only')])])),
  );
  checkIncludes(`ol with ${label} numbers from 1`, rendered, '1. only');
}

// Text directly under body is visible; its parentElement is body, not null.
checkIncludes('text directly under body renders', renderMarkdown(body(text('loose'))), 'loose');

// visibility is inherited, so a hidden parent hides its text, and a child
// that sets visibility:visible shows again, as in a browser.
check('hidden parent hides inherited text',
  renderMarkdown(body(el('div', { style: 'visibility:hidden' }, [el('p', {}, [text('ghost')])]))).includes('ghost'),
  false);
check('visible child of a hidden parent shows',
  renderMarkdown(body(el('div', { style: 'visibility:hidden' }, [el('span', { style: 'visibility:visible' }, [text('shown')])]))).includes('shown'),
  true);

if (failures > 0) {
  console.error(`\n${failures} check(s) failed`);
  process.exit(1);
}
console.log('\nall markdown checks passed');
