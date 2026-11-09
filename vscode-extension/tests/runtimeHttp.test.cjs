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

test('create and sample load expose queued receipts with no fabricated resource fields', async (t) => {
    const receipt = { operation: 'create_voice', id: '2', name: 'preview', state: 'queued', pending: true };
    const calls = captureFetch(t, 202, receipt);
    assert.deepEqual(await client().createVoice({ name: 'preview', synth_name: 'test', group_path: '1' }), receipt);
    assert.equal(calls[0].path, '/voices');
    receipt.operation = 'load_sample';
    delete receipt.name;
    assert.deepEqual(await client().loadSample('a.wav', '2'), receipt);
    assert.deepEqual(calls[1], { path: '/samples', method: 'POST', body: { id: '2', path: 'a.wav' } });
});

test('voice publication wait polls the receipt ID and reports uncertainty on expiry', async (t) => {
    const runtime = client();
    const reads = [];
    const voice = { name: 'preview', synth_name: 'test' };
    runtime.getVoice = async id => { reads.push(id); return reads.length === 3 ? voice : null; };
    runtime.sleep = async () => {};
    assert.equal(await runtime.waitForVoice('2'), voice);
    assert.deepEqual(reads, ['2', '2', '2']);
    runtime.getVoice = async () => null;
    await assert.rejects(runtime.waitForVoice('2', 0), /still unavailable; queued creation may still apply or may have failed/);
});

test('create queues closed and unsupported edits retain the exact HTTP diagnostics', async (t) => {
    captureFetch(t, 503, { error: 'queue_closed', message: 'Channel closed' });
    await assert.rejects(client().createVoice({ name: 'preview' }), /HTTP 503:.*Channel closed/);
    await assert.rejects(client().loadSample('a.wav'), /HTTP 503:.*Channel closed/);
    global.fetch = async () => new Response(JSON.stringify({ error: 'unsupported', message: 'Unsupported HTTP edit fields: gain; no edits queued' }), { status: 422 });
    await assert.rejects(client().updateVoice('v', { params: { cutoff: 321 }, gain: 0.5 }), /HTTP 422:.*gain; no edits queued/);
});

test('sample browser waits for readable voice publication before preview notes and UI state', async (t) => {
    const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
    const browser = Object.create(SampleBrowser.prototype);
    const calls = [];
    let publish;
    const publication = new Promise(resolve => { publish = resolve; });
    const runtime = {
        createVoice: async payload => { calls.push(['create', payload.name]); return { operation: 'create_voice', id: '2', state: 'queued', pending: true }; },
        waitForVoice: async id => { calls.push(['wait', id]); return publication; },
        noteOn: async (...args) => calls.push(['note', ...args]),
    };
    browser._store = { runtime, state: { samples: [{ id: '42', synthdef_name: 'test', sample_rate: 48000, num_frames: 48000 }] } };
    browser._panel = { webview: { postMessage: message => calls.push(['ui', message.type]) } };
    browser._stopSamplePlayback = async () => {};
    const preview = browser._playSampleFull('42');
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(calls, [['create', '_vibelang_chopping_preview'], ['wait', '2']]);
    publish({ name: '_vibelang_chopping_preview' });
    await preview;
    assert.deepEqual(calls.slice(2), [['note', '_vibelang_chopping_preview', 60, 0.7], ['ui', 'playbackStarted']]);
});

test('unpublished voice leaves sample preview without note-on or playback-started feedback', async (t) => {
    const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
    const browser = Object.create(SampleBrowser.prototype);
    const calls = [];
    browser._store = {
        runtime: {
            createVoice: async () => ({ operation: 'create_voice', id: '2', state: 'queued', pending: true }),
            waitForVoice: async () => { throw new Error('still unavailable; queued creation may still apply or may have failed'); },
            noteOn: async () => calls.push('note'),
        },
        state: { samples: [{ id: '42', synthdef_name: 'test' }] },
    };
    browser._stopSamplePlayback = async () => {};
    browser._panel = { webview: { postMessage: () => calls.push('ui') } };
    const original = console.error;
    console.error = () => {};
    t.after(() => { console.error = original; });
    await browser._playSampleFull('42');
    assert.deepEqual(calls, []);
});

test('full sample preview surfaces group errors without a dependent request or playback identity', async (t) => {
    const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
    const originalFetch = global.fetch;
    const originalError = console.error;
    console.error = () => {};
    t.after(() => { global.fetch = originalFetch; console.error = originalError; });
    for (const [status, error, message] of [
        [404, 'not_found', "Group 'main' not found; no creation queued"],
        [409, 'ambiguous_group', "Group 'main' is ambiguous; no creation queued"],
        [400, 'bad_request', "Invalid group metadata for path 'main'; no creation queued"],
    ]) {
        const calls = [];
        const feedback = [];
        errors.length = 0;
        global.fetch = async (url, options) => {
            calls.push({ path: new URL(url).pathname, method: options.method, body: JSON.parse(options.body) });
            return new Response(JSON.stringify({ error, message }), { status });
        };
        const browser = Object.create(SampleBrowser.prototype);
        browser._store = { runtime: client(), state: { samples: [{ id: '42', synthdef_name: 'test' }] } };
        browser._stopSamplePlayback = async () => {};
        browser._choppingPlaybackVoice = null;
        browser._panel = { webview: { postMessage: value => feedback.push(value) } };
        await browser._playSampleFull('42');
        assert.deepEqual(calls, [{ path: '/voices', method: 'POST', body: {
            name: '_vibelang_chopping_preview', synth_name: 'test', group_path: 'main', polyphony: 1,
        } }]);
        assert.deepEqual(feedback, []);
        assert.equal(browser._choppingPlaybackVoice, null);
        assert.equal(errors.length, 1);
        assert.ok(errors[0].includes(`HTTP ${status}:`));
        assert.ok(errors[0].includes(message));
    }
});


test('all exported param setters reject nonfinite duration before JSON null coercion', async (t) => {
    const calls = captureFetch(t);
    const runtime = client();
    for (const [method, entity] of [['setGroupParam', 'g/main'], ['setVoiceParam', 'lead'], ['setEffectParam', 'insert']]) {
        for (const duration of [NaN, Infinity, -Infinity]) {
            await assert.rejects(runtime[method](entity, 'cutoff', 271, duration),
                /fadeBeats must be finite; no parameter change sent/);
        }
    }
    assert.deepEqual(calls, []);
});

test('exported param setters preserve literal duration and absent/null/zero serialization', async (t) => {
    const calls = captureFetch(t);
    const runtime = client();
    for (const [method, entity, endpoint] of [['setGroupParam', 'g/main', '/groups/g%2Fmain/params/cutoff'],
        ['setVoiceParam', 'lead', '/voices/lead/params/cutoff'], ['setEffectParam', 'insert', '/effects/insert/params/cutoff']]) {
        for (const duration of [undefined, null, 0, 4, -1.5]) {
            await runtime[method](entity, 'cutoff', 271, duration);
            assert.deepEqual(calls.at(-1), { path: endpoint, method: 'PUT', body:
                duration === undefined ? { value: 271 } : { value: 271, fade_beats: duration } });
        }
    }
    assert.equal(calls.length, 15);
});


for (const withLength of [false, true]) {
    test(`canonical receipt decoding keeps pending creates and applied edits (${withLength ? 'json' : 'text'} branch)`, async t => {
        const original = global.fetch;
        t.after(() => { global.fetch = original; });
        const api = client();
        const receipt = { schema_version: 1, attempt_id: 'attempt-1', runtime_epoch: 'epoch-1', revision: '1',
            state: { state: 'accepted', details: { queue_position: null } } };
        const queued = { operation: 'create_voice', id: '2', state: 'queued', pending: true };
        let carrier = { receipt, legacy_result: queued };
        let status = 202;
        global.fetch = async () => {
            const body = JSON.stringify(carrier);
            return new Response(body, { status, headers: { 'content-type': 'application/json',
                location: '/receipts/attempt-1', ...(withLength ? { 'content-length': String(Buffer.byteLength(body)) } : {}) } });
        };
        assert.deepEqual(await api.createVoice({ synth_name: 'test', group_path: '1' }), queued);
        assert.deepEqual(api.lastMutation, carrier);
        assert.equal(api.lastMutationLocation, '/receipts/attempt-1');
        const applied = { ...receipt, state: { state: 'terminal', details: { outcome: 'applied', details: {} } } };
        carrier = { receipt: applied, related_receipts: [{ ...applied, attempt_id: 'attempt-2', revision: '2' }],
            legacy_result: { name: 'p', loop_beats: 8, events: [] } };
        status = 200;
        assert.deepEqual(await api.updatePattern('p', { loop_beats: 8 }), carrier.legacy_result);
        assert.deepEqual(api.lastMutation.related_receipts, carrier.related_receipts);
        for (const legacy of [{ name: 'p', loop_beats: 4, events: [] },
            { error: 'apply_timeout', message: 'runtime apply acknowledgement timed out; the queued mutation may still apply' }]) {
            carrier = { receipt, related_receipts: [{ ...receipt, attempt_id: 'attempt-2', revision: '2' }], legacy_result: legacy };
            status = 202;
            await assert.rejects(api.updatePattern('p', { loop_beats: 8 }), error => {
                assert.equal(error.name, 'MutationResponseError');
                assert.deepEqual(error.mutation, carrier);
                assert.equal(error.location, '/receipts/attempt-1');
                assert.match(error.message, /HTTP 202:.*may still apply/);
                if (legacy.error) { assert.match(error.message, /apply_timeout/); }
                return true;
            });
        }
        carrier = { receipt: applied, related_receipts: [receipt], legacy_result: { name: 'p', loop_beats: 8 } };
        await assert.rejects(api.updatePattern('p', { loop_beats: 8 }), /queued changes may still apply/);
        carrier = { receipt: applied, related_receipts: [{ ...receipt, state: { state: 'terminal', details: { outcome: 'partial' } } }],
            legacy_result: { name: 'm', loop_beats: 8 } };
        await assert.rejects(api.updateMelody('m', { events: [] }), /partial/);
        carrier = { receipt: applied, legacy_result: { error: 'runtime_error', message: 'exact validation detail' } };
        status = 200;
        await assert.rejects(api.updateMelody('m', { events: [] }), /exact validation detail/);
        carrier = { receipt: { ...receipt, state: { state: 'terminal', details: { outcome: 'partial', details: { fenced: true } } } },
            related_receipts: [applied], legacy_result: { error: 'runtime_error', message: 'exact backend detail' } };
        status = 409;
        await assert.rejects(api.updatePattern('p', { loop_beats: 8 }), error => {
            assert.equal(error.status, 409);
            assert.deepEqual(error.mutation, carrier);
            assert.equal(error.location, '/receipts/attempt-1');
            assert.match(error.message, /HTTP 409:.*exact backend detail/);
            return true;
        });
    });
}
