// Exercise the actual editor and client methods without VS Code or a live server.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const ts = require('typescript');

const errors = [];
let sourceAccesses = 0;
const vscode = {
    EventEmitter: class {
        event = () => {};
        fire() {}
        dispose() {}
    },
    window: { showErrorMessage: async (message) => errors.push(message) },
    workspace: new Proxy({}, { get() { sourceAccesses++; throw new Error('Live edits must not access source documents'); } }),
};
const cache = new Map();
function loadSource(file) {
    file = path.resolve(__dirname, '../src', file);
    if (cache.has(file)) return cache.get(file).exports;
    const mod = { exports: {} };
    cache.set(file, mod);
    const compiled = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
        fileName: file,
    }).outputText;
    const requireSource = (name) => {
        if (name === 'vscode') return vscode;
        if (name.startsWith('.')) return loadSource(path.resolve(path.dirname(file), name + '.ts'));
        return require(name);
    };
    new Function('require', 'module', 'exports', compiled)(requireSource, mod, mod.exports);
    return mod.exports;
}
const { RuntimeManager } = loadSource('api/runtimeManager.ts');
const { PatternEditor } = loadSource('views/patternEditor.ts');
const { MelodyEditor } = loadSource('views/melodyEditor.ts');
const { parsePatternString } = loadSource('utils/patternParser.ts');

function captureFetch(t, status = 200, value = { name: 'p', loop_beats: 8, events: [] }) {
    const original = global.fetch;
    const calls = [];
    global.fetch = async (url, options) => {
        calls.push({ path: new URL(url).pathname, method: options.method, body: JSON.parse(options.body || 'null') });
        return new Response(JSON.stringify(value), { status, headers: { 'Content-Type': 'application/json' } });
    };
    t.after(() => { global.fetch = original; });
    return calls;
}
function client() {
    return new RuntimeManager({ autoConnect: false });
}

test('pattern editor sends the exact notation/length payload tested through Axum', async (t) => {
    const calls = captureFetch(t);
    errors.length = 0;
    sourceAccesses = 0;
    const editor = Object.create(PatternEditor.prototype);
    editor._store = { runtime: client() };
    editor._lanes = [{ patternName: 'p', grid: parsePatternString('x...|..X.'), sourceLocation: { file: 'untouched.vibe', line: 1 } }];
    await editor._updatePatternViaApi(0);
    assert.equal(sourceAccesses, 0);
    assert.deepEqual(errors, []);
    assert.deepEqual(calls, [{ path: '/patterns/p', method: 'PATCH', body: { pattern_string: 'x... | ..X.', loop_beats: 8 } }]);
});

test('piano roll sends resolved polyphonic events without lane parsing or source write-back', async (t) => {
    const calls = captureFetch(t);
    errors.length = 0;
    sourceAccesses = 0;
    const editor = Object.create(MelodyEditor.prototype);
    editor._store = { runtime: client() };
    editor._currentMelody = {
        melodyName: 'm', sourceLocation: { file: 'untouched.vibe', line: 1 },
        grid: { totalBeats: 8, notes: [
            { startBeat: 0.25, midiNote: 60, duration: 1.5, velocity: 0.75 },
            { startBeat: 0.25, midiNote: 64, duration: 0.5, velocity: 0.5 },
        ] },
    };
    await editor._updateMelodyViaApi();
    assert.equal(sourceAccesses, 0);
    assert.deepEqual(errors, []);
    assert.deepEqual(calls, [{ path: '/melodies/m', method: 'PATCH', body: {
        events: [
            { beat: 0.25, note: '60', duration: 1.5, velocity: 0.75 },
            { beat: 0.25, note: '64', duration: 0.5, velocity: 0.5 },
        ], loop_beats: 8,
    } }]);
});

test('all immediate control methods send JSON and return observed state', async (t) => {
    const state = { name: 'm', status: { state: 'stopped' } };
    const calls = captureFetch(t, 200, state);
    const runtime = client();
    assert.deepEqual(await runtime.startPattern('p'), state);
    assert.deepEqual(await runtime.stopPattern('p', 0), state);
    assert.deepEqual(await runtime.startMelody('m', 0), state);
    assert.deepEqual(await runtime.stopMelody('m'), state);
    assert.deepEqual(calls.map(c => c.body), [{}, { quantize_beats: 0 }, { quantize_beats: 0 }, {}]);
});

test('positive quantization rejection preserves full server error details', async (t) => {
    const calls = captureFetch(t, 422, { error: 'unsupported', message: 'positive quantize_beats is unsupported' });
    await assert.rejects(client().startPattern('p', 4), /HTTP 422:.*positive quantize_beats is unsupported/);
    assert.deepEqual(calls[0].body, { quantize_beats: 4 });
});

test('missing mutations throw while missing reads stay nullable', async (t) => {
    captureFetch(t, 404, { error: 'not_found', message: 'Pattern missing' });
    const runtime = client();
    assert.equal(await runtime.getPattern('missing'), null);
    await assert.rejects(runtime.updatePattern('missing', { loop_beats: 8 }), /HTTP 404:.*Pattern missing/);
    await assert.rejects(runtime.updateMelody('missing', { events: [] }), /HTTP 404:/);
});

test('editors surface apply/backend errors without writing source', async (t) => {
    captureFetch(t, 500, { error: 'runtime_error', message: 'backend sync failed: test evidence' });
    errors.length = 0;
    const pattern = Object.create(PatternEditor.prototype);
    pattern._store = { runtime: client() };
    pattern._lanes = [{ patternName: 'p', grid: parsePatternString('x...') }];
    await pattern._updatePatternViaApi(0);
    const melody = Object.create(MelodyEditor.prototype);
    melody._store = pattern._store;
    melody._currentMelody = { melodyName: 'm', grid: { totalBeats: 4, notes: [] } };
    await melody._updateMelodyViaApi();
    assert.equal(errors.length, 2);
    for (const message of errors) assert.match(message, /Live .* edit failed: HTTP 500:.*backend sync failed: test evidence/);
});

test('mutation timeout leaves enough time for the five-second apply acknowledgement', async (t) => {
    captureFetch(t);
    const original = global.setTimeout;
    const delays = [];
    global.setTimeout = (callback, delay, ...args) => {
        delays.push(delay);
        return original(callback, delay, ...args);
    };
    t.after(() => { global.setTimeout = original; });
    const runtime = client();
    await runtime.updatePattern('p', { loop_beats: 8 });
    await runtime.getPattern('p');
    assert.deepEqual(delays, [6000, 2000]);
});
