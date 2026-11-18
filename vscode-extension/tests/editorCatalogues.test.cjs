const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const ts = require('typescript');
const { parseDefinitions, generateCatalogue } = require('../scripts/generate-stdlib-metadata');
const { validateApiNames } = require('../scripts/validate-editor-catalogues');
const { syncUGenProjections } = require('../scripts/add-snake-case-names');

const extension = path.resolve(__dirname, '..');
const root = path.resolve(extension, '..');

function ugenProjectionFixture() {
    const directory = fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'vibelang-ugen-ownership-'));
    const authority = 'api/contract/native-v1-reconciliation.json';
    const files = JSON.parse(fs.readFileSync(path.join(root, authority))).source_files;
    const canonical = 'crates/vibelang-dsp/ugen_manifests/';
    const lsp = 'crates/vibelang-lsp/src/data/ugen_manifests/';
    const paths = [authority, ...Object.keys(files).filter(file => file.startsWith(canonical) || file.startsWith(lsp))];
    paths.push(...paths.filter(file => file.startsWith(lsp)).map(file => file.replace(lsp, 'vscode-extension/ugen_manifests/')));
    for (const file of paths) {
        fs.mkdirSync(path.dirname(path.join(directory, file)), { recursive: true });
        fs.copyFileSync(path.join(root, file), path.join(directory, file));
    }
    return directory;
}

test('UGen helper uses canonical bytes and keeps repeated generation/check stable', () => {
    const directory = ugenProjectionFixture();
    try {
        fs.writeFileSync(path.join(directory, 'vscode-extension/ugen_manifests/multichannel.json'), '[]\n');
        syncUGenProjections(directory, false);
        const canonical = path.join(directory, 'crates/vibelang-dsp/ugen_manifests');
        for (const target of ['crates/vibelang-lsp/src/data/ugen_manifests', 'vscode-extension/ugen_manifests']) {
            for (const file of fs.readdirSync(path.join(directory, target))) {
                assert.deepEqual(fs.readFileSync(path.join(directory, target, file)), fs.readFileSync(path.join(canonical, file)));
            }
        }
        syncUGenProjections(directory, false);
        syncUGenProjections(directory, true);
    } finally { fs.rmSync(directory, { recursive: true, force: true }); }
});

test('UGen helper rejects canonical, consumed and path-set tampering before writes', () => {
    const directory = ugenProjectionFixture();
    try {
        syncUGenProjections(directory, false);
        const untouched = path.join(directory, 'crates/vibelang-lsp/src/data/ugen_manifests/info.json');
        const before = fs.readFileSync(untouched);
        for (const base of ['crates/vibelang-dsp/ugen_manifests', 'crates/vibelang-lsp/src/data/ugen_manifests', 'vscode-extension/ugen_manifests']) {
            const file = path.join(directory, base, 'math.json');
            const original = fs.readFileSync(file);
            for (const check of [false, true]) {
                fs.appendFileSync(file, ' ');
                assert.throws(() => syncUGenProjections(directory, check));
                assert.deepEqual(fs.readFileSync(untouched), before);
                fs.writeFileSync(file, original);
                fs.unlinkSync(file);
                assert.throws(() => syncUGenProjections(directory, check));
                fs.writeFileSync(file, original);
                const extra = path.join(directory, base, 'unexpected.json');
                fs.writeFileSync(extra, '[]');
                assert.throws(() => syncUGenProjections(directory, check));
                fs.unlinkSync(extra);
            }
        }
        syncUGenProjections(directory, true);
    } finally { fs.rmSync(directory, { recursive: true, force: true }); }
});
const catalogue = generateCatalogue();
const vscode = {
    workspace: { workspaceFolders: undefined },
    CompletionItemKind: { Function: 1, Keyword: 2, Class: 3, Module: 4, Value: 5 },
    CompletionItem: class { constructor(label, kind) { this.label = label; this.kind = kind; } },
    SnippetString: class { constructor(value) { this.value = value; } },
    MarkdownString: class { constructor(value) { this.value = value; } },
};
const cache = new Map();
function loadSource(file) {
    file = path.resolve(extension, 'src', file);
    if (cache.has(file)) return cache.get(file).exports;
    const module = { exports: {} };
    cache.set(file, module);
    const compiled = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 }, fileName: file,
    }).outputText;
    const requireSource = name => name === 'vscode' ? vscode
        : name.startsWith('.') ? loadSource(path.resolve(path.dirname(file), name + '.ts')) : require(name);
    new Function('require', 'module', 'exports', compiled)(requireSource, module, module.exports);
    return module.exports;
}
const { DataLoader } = loadSource('utils/dataLoader.ts');
const { VibelangCompletionItemProvider } = loadSource('features/completion.ts');
function browserCatalogue(ugenData = {}) {
    const stdlibData = {};
    for (const item of catalogue.synthdefs) {
        const category = stdlibData[item.category] ||= { subcategories: {} };
        const entries = category.subcategories[item.subcategory || 'other'] ||= [];
        entries.push({ ...item, type: item.type === 'instrument' ? 'synthdef' : 'fx' });
    }
    const source = fs.readFileSync(path.join(root, 'landing-page/src/data/autocompleteData.js'), 'utf8')
        .replace(/^import .*;$/gm, '').replace(/export /g, '');
    return new Function('stdlibData', 'stdlibCategories', 'ugenData', source + '\nreturn { functions, methods, getSynthdefs, getUGens };')
        (stdlibData, Object.keys(stdlibData), ugenData);
}
async function provider(text = '') {
    DataLoader.clearCache();
    return new VibelangCompletionItemProvider(extension).provideCompletionItems(
        { lineAt: () => ({ text }), getText: () => text, offsetAt: position => position.character },
        { line: 0, character: text.length }, {}, {});
}

const snippets = {
    set_quantization: 'set_quantization(${1:4})', note: 'note("${1:C4}")',
    chord: 'chord("${1:Cmaj7}", ${2:4})', scale: 'scale("${1:C}", "${2:minor}", ${3:4})',
};

test('real VS Code provider inserts the exact registered helper signatures', async () => {
    const items = await provider();
    for (const [name, snippet] of Object.entries(snippets)) {
        const matching = items.filter(item => item.label === name);
        assert.equal(matching.length, 1, name);
        assert.equal(matching[0].insertText.value, snippet);
    }
});

test('method entries are offered only after a dot and string arguments are quoted', async () => {
    const top = await provider();
    assert(!top.some(item => item.label === 'get_param'));
    const methods = await provider('lead.');
    assert.equal(methods.find(item => item.label === 'get_param').insertText.value, 'get_param("${1:cutoff}")');
    assert.equal(methods.find(item => item.label === 'synth').insertText.value, 'synth("${1:name}")');
    // `note` after a dot is the MidiDevice.note(...) default-note method
    // (09bf657c), never the top-level note-name parser `note(string)`.
    const notes = methods.filter(item => item.label === 'note');
    assert.equal(notes.length, 1);
    assert(notes[0].documentation.value.includes('method on MidiDevice registration'));
    assert(!notes[0].documentation.value.includes('note(_: string)'));
    assert(top.some(item => item.label === 'note' && item.documentation.value.includes('note(_: string)')));
});

test('source-backed names exclude fictional APIs in every maintained catalogue', () => {
    assert(validateApiNames() > 0);
    const api = DataLoader.loadRhaiApi(extension);
    const browser = browserCatalogue();
    for (const name of ['scene', 'automation', 'load_vst_instrument', 'define_macro', 'get_voice', 'midi_map', 'melody_gen']) {
        assert(!api.some(item => item.name === name));
        assert(!browser.functions.some(item => item.name === name));
    }
});

test('exported browser helper snippets match the engine-tested snippets', () => {
    const browser = browserCatalogue();
    for (const [name, snippet] of Object.entries(snippets)) {
        assert.equal(browser.functions.find(item => item.name === name).insertText, snippet);
    }
    for (const name of ['load_sfz', 'record', 'midi_device', 'looper']) {
        assert(!browser.functions.some(item => item.name === name), `${name} is native only`);
    }
});

test('generator parses actual chain/body_map definitions and ignores commented examples', () => {
    const result = parseDefinitions(`
        // define_synthdef("fictional").body(|| {});
        /* define_fx("fictional_fx").body(|| {}); */
        define_synthdef("chain").input("in").param("cutoff", 2000.0).body_map(|p| { p.inputs["in"] });
        define_synthdef("builder", |builder| { builder.param("level", 0.0).body_map(|p| { p.level }); });
    `);
    assert.deepEqual(result.map(item => [item.name, item.params]), [
        ['chain', [{ name: 'cutoff', default: 2000 }]], ['builder', [{ name: 'level', default: 0 }]],
    ]);
    assert.deepEqual(catalogue, JSON.parse(fs.readFileSync(path.join(extension, 'src/data/stdlib.json'), 'utf8')));
});

test('exported editor loader exposes shipped lowpass/looper defaults and native scope', () => {
    DataLoader.clearCache();
    const items = DataLoader.loadStdlib(extension);
    for (const name of ['lowpass_mono', 'lowpass_stereo', 'looper_audio', 'looper_audio_stereo']) {
        const item = items.find(item => item.name === name);
        assert(item, name);
        assert(fs.existsSync(path.join(root, 'crates/vibelang-std/stdlib', item.sourcePath)));
        assert(item.params.some(param => param.name === (name.startsWith('lowpass') ? 'cutoff' : 'head')));
        if (name.startsWith('looper')) assert.equal(item.availability, 'native');
    }
    const browserNames = browserCatalogue().getSynthdefs().map(item => item.name);
    assert(browserNames.includes('lowpass_mono'));
    assert(browserNames.includes('lowpass_stereo'));
    assert(!browserNames.includes('looper_audio'));
});

test('editor UGen loader/provider exposes zero BufWr outputs without demand or plugin suggestions', async () => {
    DataLoader.clearCache();
    const definitions = await DataLoader.loadUGens(extension);
    assert.equal(definitions.find(item => item.name === 'BufWr').outputs, 0);
    const items = await provider();
    assert(items.find(item => item.label === 'buf_wr_ar').documentation.value.includes('**Outputs:** 0'));
    assert(!items.some(item => /_demand$/.test(item.label)));
    assert(!definitions.some(item => item.requires_plugin || item.unavailable_reason));
    // Pseudo UGens are offered only when they are runtime-rated, which the DSP
    // build requires to have a codegen lowering; builder-only pseudo entries
    // such as ExpLin (unavailable_reason) stay hidden.
    assert(definitions.some(item => item.name === 'LinLin' && item.pseudo));
    assert(!definitions.some(item => item.name === 'ExpLin'));
    assert(definitions.filter(item => item.pseudo).every(item =>
        item.rates.some(rate => ['ar', 'kr', 'ir'].includes(rate)) && !item.rates.includes('builder')));
});

test('browser UGen catalogue excludes demand, builder and unavailable/plugin-only inventory entries', () => {
    const browser = browserCatalogue({ buffers: [
        { name: 'BufWr', functions: ['buf_wr_ar'], rates: ['ar'], inputs: [], outputs: 0 },
        { name: 'Dseq', functions: ['dseq_demand'], rates: ['demand'], inputs: [] },
        { name: 'Envelope', functions: ['envelope'], rates: ['builder'], inputs: [] },
        { name: 'Unavailable', functions: ['unavailable_ar'], unavailable_reason: 'stub', inputs: [] },
        { name: 'Plugin', functions: ['plugin_ar'], requires_plugin: 'external', inputs: [] },
    ] });
    assert.deepEqual(browser.getUGens().map(item => item.name), ['buf_wr_ar']);
    assert.equal(browser.getUGens()[0].outputs, 0);
});
