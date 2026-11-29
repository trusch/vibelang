// Extract source, never load JSX/components or execute Lisp/Rhai. This bounded
// interpreter accepts only the shipped literal Tempel/YAS forms and fails closed
// if the template format gains expressions, transforms, or dynamic defaults.
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');

// @babel/parser is pinned by landing-page/package-lock.json (vite toolchain);
// resolve it from that install only, never from whatever happens to be on the
// caller's module path, and fail with the setup step when it is absent.
function babelParser(root) {
  const base = path.join(root, 'landing-page');
  let resolved;
  try {
    resolved = require.resolve('@babel/parser', { paths: [base] });
  } catch (error) {
    throw new Error(`precondition: @babel/parser must be installed under ${base}/node_modules ` +
      '(run `npm ci` in landing-page, or symlink an existing landing-page/node_modules into this checkout)');
  }
  return require(resolved);
}

function web(root) {
  const parser = babelParser(root);
  const result = [];
  for (const [file, variable, field] of [
    ['CodeDemo.jsx', 'demos', 'code'], ['Playground.jsx', 'TEMPLATES', 'script']
  ]) {
    const ast = parser.parse(fs.readFileSync(path.join(root, 'landing-page/src/components', file), 'utf8'), {
      sourceType: 'module', plugins: ['jsx']
    });
    const declarations = ast.program.body.filter(n => n.type === 'VariableDeclaration').flatMap(n => n.declarations);
    const literal = n => {
      if (n.type === 'StringLiteral') return n.value;
      assert.equal(n.type, 'TemplateLiteral');
      assert.equal(n.expressions.length, 0, 'script interpolation needs explicit review');
      assert.equal(n.quasis.length, 1);
      assert.notEqual(n.quasis[0].value.cooked, null);
      return n.quasis[0].value.cooked;
    };
    const array = declarations.find(n => n.id.name === variable).init;
    assert.equal(array.type, 'ArrayExpression');
    for (const item of array.elements) {
      assert.equal(item.type, 'ObjectExpression');
      const property = key => item.properties.find(p => p.type === 'ObjectProperty' && p.key.name === key).value;
      const id = literal(property('id'));
      let script = property(field);
      if (script.type === 'Identifier') {
        assert.equal(script.name, 'DEFAULT_SCRIPT');
        script = declarations.find(n => n.id.name === script.name).init;
      }
      result.push([`${file}/${id}`, literal(script)]);
    }
  }
  assert.deepEqual(result.map(([id]) => id), [
    ...['sound-design', 'sandstorm', 'da-funk', 'ambient-pad', 'custom-synth', 'arrangement', 'midi-out'].map(x => `CodeDemo.jsx/${x}`),
    ...['house', 'dnb', 'ambient', 'acid', 'lofi'].map(x => `Playground.jsx/${x}`)
  ]);
  return result;
}

// The Lisp reader is deliberately limited to lists, strings, symbols, quote and
// comments. Only (p STRING [SYMBOL]) and the bare cursor p can be expanded.
function lisp(source) {
  let i = 0;
  function whitespace() {
    while (i < source.length) {
      if (/\s/.test(source[i])) i++;
      else if (source[i] === ';') { while (i < source.length && source[i] !== '\n') i++; }
      else break;
    }
  }
  function read() {
    whitespace();
    const c = source[i++];
    if (c === '(') {
      const list = [];
      for (;;) { whitespace(); assert.ok(i < source.length, 'unterminated Lisp list'); if (source[i] === ')') { i++; return list; } list.push(read()); }
    }
    if (c === "'") return { quote: read() };
    if (c === '"') {
      let value = '';
      while (i < source.length) {
        const next = source[i++];
        if (next === '"') return { string: value };
        if (next !== '\\') value += next;
        else {
          const escaped = source[i++];
          assert.ok(['n', 't', 'r', '"', '\\'].includes(escaped), `unsupported Lisp escape ${escaped}`);
          value += ({ n: '\n', t: '\t', r: '\r' })[escaped] ?? escaped;
        }
      }
      throw Error('unterminated Lisp string');
    }
    assert.ok(c && c !== ')', 'unexpected Lisp token');
    let symbol = c;
    while (i < source.length && !/[\s()]/.test(source[i])) symbol += source[i++];
    return { symbol };
  }
  const forms = [];
  while (true) { whitespace(); if (i === source.length) break; forms.push(read()); }
  return forms;
}

const keys = ['voi', 'grp', 'pat', 'mel', 'fx', 'loop', 'cc'];
const changed = {
  yas: { voi: ['snare', 'kick_808', '0.5'], grp: ['percussion', 'Percussion'], pat: ['pulse', 'kick', 'x.x.'], mel: ['phrase', 'kick', 'D4 F4'], fx: ['hall', 'reverb', '0.7'], loop: ['Controller', 'kick'], cc: ['Controller', '21', 'group("Percussion")', 'amp'] },
  tempel: { voi: ['snare', 'snare', 'kick_808', '0.5'], grp: ['percussion', 'Percussion'], pat: ['pulse', 'pulse', 'kick', 'x.x.'], mel: ['phrase', 'phrase', 'kick', 'D4 F4'], fx: ['hall', 'hall', 'reverb', '0.7'], loop: ['Controller', 'kick'], cc: ['Controller', '21', 'group("Percussion")', 'amp'] }
};

function yas(source, substitutions) {
  assert.ok(source.includes('# --\n'));
  const body = source.split('# --\n')[1];
  const values = new Map([[0, '']]);
  return body.replace(/\$\{(\d+):([^{}]*)\}|\$(\d+)/g, (_, index, fallback, mirror) => {
    const id = Number(index ?? mirror);
    if (index !== undefined) {
      assert.ok(!values.has(id), `duplicate YAS definition ${id}`);
      values.set(id, substitutions?.[id - 1] ?? fallback);
    }
    assert.ok(values.has(id), `undefined YAS mirror ${id}`);
    return values.get(id);
  });
}

function emacs(root) {
  const forms = lisp(fs.readFileSync(path.join(root, 'emacs/vibelang-templates.el'), 'utf8'));
  const definition = forms.find(n => Array.isArray(n) && n[0]?.symbol === 'defvar' && n[1]?.symbol === 'vibelang-tempel-templates');
  const templates = definition[2].quote.slice(1);
  assert.deepEqual(templates.map(n => n[0].string), keys);
  const result = [];
  for (const family of ['tempel', 'yas']) for (const variant of ['default', 'changed']) for (const key of keys) {
    const replacements = variant === 'changed' ? changed[family][key] : undefined;
    let script;
    if (family === 'yas') {
      const source = fs.readFileSync(path.join(root, 'emacs/vibelang-snippets/vibelang-mode', key), 'utf8');
      assert.ok(source.includes(`# key: ${key}\n`));
      script = yas(source, replacements);
      assert.ok(!script.includes('$'), 'unhandled YAS construct');
    } else {
      let placeholder = 0;
      script = templates.find(n => n[0].string === key).slice(1).map(n => {
        if (n.string !== undefined) return n.string;
        if (n.symbol === 'p') return '';
        assert.ok(Array.isArray(n) && n[0]?.symbol === 'p' && n[1]?.string !== undefined && n.length >= 2 && n.length <= 3);
        if (n.length === 3) assert.ok(n[2].symbol, 'dynamic Tempel field');
        return replacements?.[placeholder++] ?? n[1].string;
      }).join('');
      if (replacements) assert.equal(placeholder, replacements.length);
    }
    result.push([`${family}/${variant}/${key}`, script]);
  }
  assert.equal(result.length, 28);
  return result;
}

function inventory(root) {
  const read = p => fs.readFileSync(path.join(root, p), 'utf8');
  const active = ['README.md', 'GETTING_STARTED.md', 'RELEASE_NOTES.md', 'emacs/README.md', 'kb/voice-multioutput-howto.md', 'kb/looper-howto.md', 'kb/granular-sampler-howto.md', 'kb/granular-sampler-tape-howto.md'];
  for (const file of active) for (const match of read(file).matchAll(/\[[^\]]*\]\(([^\s)]+)\)/g)) {
    const href = match[1];
    if (/^(?:[a-z]+:|#)/i.test(href)) continue;
    const [pathname, anchor] = href.split('#');
    const target = path.resolve(root, path.dirname(file), pathname);
    assert.ok(target.startsWith(root + path.sep));
    assert.ok(fs.existsSync(target), `${file}: ${href}`);
    if (anchor && path.extname(target) === '.md') {
      const headings = fs.readFileSync(target, 'utf8').split('\n').filter(l => /^#{1,6} /.test(l));
      const ids = headings.map(l => l.replace(/^#+ /, '').toLowerCase().replace(/[^\p{L}\p{N}_\- ]/gu, '').replace(/ /g, '-'));
      assert.ok(ids.includes(decodeURIComponent(anchor)), `${file}: missing ${anchor}`);
    }
  }
  assert.ok(read('emacs/vibelang-lsp.el').includes("'(\"vibe\" \"lsp\")"));
  const api = JSON.parse(read('vscode-extension/src/data/rhai-api.json'));
  // Generated from the registered engine by xtask public_artifacts (cd2dba7b):
  // one entry per Rhai overload, positional `_` names, Rust-derived types.
  for (const signature of [
    'set_quantization(_: f64)', 'set_quantization(_: i64)', 'note(_: string) -> i64',
    'chord(_: string) -> array<Dynamic>', 'chord(_: string, _: i64) -> array<Dynamic>',
    'scale(_: string, _: string) -> array<Dynamic>', 'scale(_: string, _: string, _: i64) -> array<Dynamic>',
  ]) {
    assert.ok(api.some(x => x.signature === signature), signature);
  }
  const catalogue = JSON.parse(read('vscode-extension/src/data/stdlib.json'));
  for (const item of catalogue.synthdefs) assert.ok(fs.existsSync(path.join(root, 'crates/vibelang-std/stdlib', item.sourcePath)), item.sourcePath);
  for (const file of ['crates/vibelang-lsp/src/data/ugen_manifests/buffers.json', 'vscode-extension/ugen_manifests/buffers.json']) {
    assert.equal(JSON.parse(read(file)).find(x => x.name === 'BufWr').outputs, 0);
  }
  for (const name of ['lowpass_mono', 'lowpass_stereo', 'looper_audio', 'looper_audio_stereo']) assert.ok(catalogue.synthdefs.some(x => x.name === name));
  const scripts = web(root);
  for (const [id, script] of scripts) for (const match of script.matchAll(/import\s+"([^"]+)"/g)) {
    assert.ok(fs.existsSync(path.join(root, 'crates/vibelang-std', match[1])), `${id}: ${match[1]}`);
  }
  return [['inventory', '12 website scripts, 28 bounded template expansions, active links and structured signatures']];
}

if (require.main === module) {
  const [mode, root] = process.argv.slice(2);
  const entries = ({ web, emacs, inventory })[mode](path.resolve(root));
  for (const [id, source] of entries) { assert.ok(!id.includes('\0') && !source.includes('\0')); process.stdout.write(`${id}\0${source}\0`); }
}
module.exports = { web, emacs, inventory };
