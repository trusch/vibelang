// Invoked by the Rust ui_contract_tests harness; fetch uses real Axum responses.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const readline = require('node:readline');
const ts = require('typescript');

console.log = console.error = () => {};
const responses = readline.createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const requests = [];
global.fetch = async (url, options) => {
    const request = { kind: 'request', path: new URL(url).pathname,
        method: options.method || 'GET', headers: options.headers, body: options.body || '' };
    requests.push(request);
    process.stdout.write(JSON.stringify(request) + '\n');
    const next = await responses.next();
    assert.equal(next.done, false, 'Axum must return the actual response');
    const response = JSON.parse(next.value);
    assert.equal(response.kind, 'response');
    return new Response(response.body || null, { status: response.status, headers: response.headers });
};

const errors = [];
let sourceAccesses = 0;
const vscode = {
    EventEmitter: class { event = () => {}; fire() {} dispose() {} },
    window: { showErrorMessage: async message => errors.push(message) },
    workspace: new Proxy({}, { get() { sourceAccesses++; throw new Error('unexpected source write-back'); } }),
};
const cache = new Map();
function loadSource(file) {
    file = path.resolve(__dirname, '../src', file);
    if (cache.has(file)) return cache.get(file).exports;
    const mod = { exports: {} };
    cache.set(file, mod);
    const source = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
        fileName: file,
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
    }).outputText;
    const requireSource = name => {
        if (name === 'vscode') return vscode;
        if (name.startsWith('.')) return loadSource(path.resolve(path.dirname(file), name + '.ts'));
        return require(name);
    };
    new Function('require', 'module', 'exports', source)(requireSource, mod, mod.exports);
    return mod.exports;
}
const { RuntimeManager } = loadSource('api/runtimeManager.ts');
const { PatternEditor } = loadSource('views/patternEditor.ts');
const { MelodyEditor } = loadSource('views/melodyEditor.ts');
const { parsePatternString } = loadSource('utils/patternParser.ts');
const runtime = new RuntimeManager({ autoConnect: false });
function editors(patternName = 'p', melodyName = 'm') {
    const panel = { webview: { postMessage() {} } };
    const pattern = Object.create(PatternEditor.prototype);
    pattern._panel = panel;
    pattern._store = { runtime };
    pattern._lanes = [{ patternName, grid: parsePatternString('....|....'),
        sourceLocation: { file: 'untouched.vibe', line: 1 } }];
    const melody = Object.create(MelodyEditor.prototype);
    melody._panel = panel;
    melody._store = pattern._store;
    melody._currentMelody = { melodyName, grid: { totalBeats: 8, notes: [] },
        sourceLocation: { file: 'untouched.vibe', line: 2 } };
    return { pattern, melody };
}
const chord = { totalBeats: 8, notes: [
    { startBeat: 0.25, midiNote: 60, duration: 1.5, velocity: 0.75 },
    { startBeat: 0.25, midiNote: 64, duration: 0.5, velocity: 0.5 },
] };

async function editRoundtrip(patternName = 'p', melodyName = 'm') {
    const { pattern, melody } = editors(patternName, melodyName);
    await pattern._handleMessage({ command: 'updateStep', laneIndex: 0, stepIndex: 0, velocity: 1, accent: false });
    await pattern._handleMessage({ command: 'updateStep', laneIndex: 0, stepIndex: 6, velocity: 1, accent: true });
    await melody._handleMessage({ command: 'updateGrid', grid: structuredClone(chord) });
    const p = await runtime.getPattern(patternName);
    const m = await runtime.getMelody(melodyName);
    assert.equal(p.name, patternName);
    assert.equal(p.loop_beats, 8);
    assert.deepEqual(p.events.map(e => e.beat), [0, 6]);
    assert.equal(p.events[1].params.amp, 1);
    assert.equal(m.name, melodyName);
    assert.equal(m.loop_beats, 8);
    assert.deepEqual(m.events.map(e => [e.beat, e.note, e.duration, e.velocity]),
        [[0.25, '60', 1.5, 0.75], [0.25, '64', 0.5, 0.5]]);
    assert.deepEqual(errors, []);
    assert.equal(pattern._lanes[0].locallyModified, true);
    assert.equal(melody._currentMelody.locallyModified, true);
    await pattern._handleMessage({ command: 'clearLane', laneIndex: 0 });
    await melody._handleMessage({ command: 'updateGrid', grid: { totalBeats: 8, notes: [] } });
    assert.deepEqual((await runtime.getPattern(patternName)).events, []);
    assert.deepEqual((await runtime.getMelody(melodyName)).events, []);
}

async function httpOperation(method, endpoint, body) {
    const response = await fetch('http://localhost:1605' + endpoint, {
        method, headers: { 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    return { status: response.status, body: text ? JSON.parse(text) : null };
}

async function extensionScenario(scenario) {
    switch (scenario) {
        case 'extension-rejections': {
            const before = await runtime.getVoice('v');
            for (const fields of [{ gain: 0 }, { synth_name: 'other', polyphony: 2 }]) {
                await assert.rejects(runtime.updateVoice('v', { params: { cutoff: 321 }, ...fields }),
                    /HTTP 422:.*no edits queued/);
            }
            await assert.rejects(runtime.updateTransport({ bpm: 131, quantization_beats: 8 }),
                /HTTP 422:.*quantization_beats; no edits queued/);
            await assert.rejects(runtime.updateSequence('s', { loop_beats: 32, clips: [] }),
                /HTTP 422:.*loop_beats, clips; no edits queued/);
            for (const [fields, detail] of [[{ gain: 0 }, 'gain'], [{ sample: '' }, 'sample'],
                [{ sfz: '' }, 'sfz'], [{ gain: 0.7, sample: '42', sfz: 'piano' }, 'gain, sample, sfz']]) {
                await assert.rejects(runtime.createVoice({ name: 'rejected', synth_name: 'test',
                    group_path: 'g/main', params: { amp: 0.25 }, ...fields }),
                    new RegExp('HTTP 422:.*fields: ' + detail + '; no creation queued'));
            }
            assert.deepEqual(await runtime.getVoice('v'), before);
            break;
        }
        case 'extension-supported': {
            const before = await runtime.getVoice('v');
            const accepted = await runtime.updateVoice('v', { gain: null, synth_name: null,
                polyphony: null, params: { cutoff: 321, amp: 0.5 } });
            assert.deepEqual(accepted, before, 'legacy result describes pre-processing state');
            assert.equal(runtime.lastMutation.receipt.state.state, 'accepted');
            assert.equal((await runtime.getVoice('v')).params.cutoff, 321);
            assert.equal((await runtime.getVoice('v')).gain, 0.5);
            const transport = await runtime.getTransport();
            const queued = await runtime.updateTransport({ quantization_beats: null, bpm: 131,
                time_signature: { numerator: 3, denominator: 4 } });
            assert.equal(queued.bpm, transport.bpm);
            const published = await runtime.getTransport();
            assert.equal(published.bpm, 131);
            assert.deepEqual(published.time_signature, { numerator: 3, denominator: 4 });
            await runtime.triggerVoice('v');
            await runtime.noteOn('v', 64, 0.7);
            assert.equal((await runtime.getVoice('v')).gain, 0.5);
            break;
        }
        case 'extension-creates': {
            const queued = await runtime.createVoice({ name: 'independent/preview', synth_name: 'test',
                group_path: 'g/main', gain: null, sample: null, sfz: null, params: { amp: 0.25 } });
            assert.deepEqual(Object.keys(queued).sort(), ['id', 'name', 'operation', 'pending', 'state']);
            assert.equal(queued.operation, 'create_voice');
            assert.equal(queued.state, 'queued');
            assert.equal(queued.pending, true);
            assert.equal(runtime.lastMutation.receipt.state.state, 'accepted');
            assert.deepEqual(runtime.lastMutation.legacy_result, queued);
            assert.equal(runtime.lastMutationLocation, '/receipts/' + runtime.lastMutation.receipt.attempt_id);
            const voice = await runtime.waitForVoice(queued.id);
            assert.equal(voice.group_path, '37');
            assert.equal(voice.gain, 0.25);
            const sample = await runtime.loadSample('independent.wav', '42');
            assert.deepEqual(sample, { operation: 'load_sample', id: '42', state: 'queued', pending: true });
            assert.equal(await runtime.getSample(sample.id), null);
            assert.equal((await runtime.getSample(sample.id)).path, 'independent.wav');
            // RuntimeManager has no createSequence entrypoint: exercise the public HTTP endpoint.
            const sequence = await httpOperation('POST', '/sequences', { name: 'independent/sequence',
                loop_beats: 12, clips: [] });
            assert.equal(sequence.status, 202);
            assert.equal(sequence.body.receipt.schema_version, 1);
            assert.equal(sequence.body.receipt.state.state, 'accepted');
            assert.ok(sequence.body.receipt.attempt_id);
            assert.ok(sequence.body.receipt.revision);
            assert.equal(sequence.body.related_receipts, undefined);
            assert.deepEqual(sequence.body.legacy_result, { operation: 'create_sequence', id: sequence.body.legacy_result.id,
                name: 'independent/sequence', state: 'queued', pending: true });
            const endpoint = '/sequences/' + sequence.body.legacy_result.id;
            assert.equal((await httpOperation('GET', endpoint)).status, 404);
            const published = await httpOperation('GET', endpoint);
            assert.equal(published.status, 200);
            assert.equal(published.body.loop_beats, 12);
            break;
        }
        case 'extension-closed': {
            await assert.rejects(runtime.createVoice({ synth_name: 'test', group_path: 'g/main' }), /HTTP 503:.*closed/);
            await assert.rejects(runtime.loadSample('independent.wav', '42'), /HTTP 503:.*closed/);
            const reply = await httpOperation('POST', '/sequences', { name: 'closed' });
            assert.equal(reply.status, 503);
            assert.equal(reply.body.receipt.state.details.outcome, 'rejected');
            assert.equal(reply.body.receipt.state.details.details.code, 'queue_closed');
            assert.equal(reply.body.receipt.revision, null);
            assert.equal(reply.body.legacy_result.error, 'queue_closed');
            assert.equal(reply.body.pending, undefined);
            assert.equal(await runtime.getVoice('2'), null);
            assert.equal(await runtime.getSample('42'), null);
            break;
        }
        case 'extension-groups': {
            for (const reference of ['main', 'g/main']) {
                await assert.rejects(runtime.muteGroup(reference), /HTTP 409:.*ambiguous/);
                await assert.rejects(runtime.updateGroup(reference, { params: { amp: 0.25 } }), /HTTP 409:.*ambiguous/);
                const fade = await httpOperation('POST', '/fades/group/' + encodeURIComponent(reference),
                    { param: 'amp', to: 0.25, duration_beats: 4 });
                assert.equal(fade.status, 409);
                assert.equal(fade.body.error, 'ambiguous_group');
            }
            await assert.rejects(runtime.muteGroup('99999'), /HTTP 404:/);
            await runtime.muteGroup('37');
            assert.equal((await runtime.getGroup('37')).muted, true);
            assert.equal((await runtime.getGroup('other/main')).muted, false);
            await runtime.updateGroup('other/main', { params: { amp: 0.25 } });
            assert.equal((await runtime.getGroup('other/main')).params.amp, 0.25);
            await runtime.setGroupParam('unique', 'pan', 0.5);
            assert.equal((await runtime.getGroup('unique')).params.pan, 0.5);
            const fade = await httpOperation('POST', '/fades/group/other%2Fmain',
                { param: 'amp', from: 0.25, to: 0.125, duration_beats: 0 });
            assert.equal(fade.status, 202);
            assert.equal(fade.body.receipt.state.state, 'accepted');
            assert.equal(fade.body.receipt.request.kind.details.domain, 'fade');
            assert.equal(fade.body.receipt.request.kind.details.operation, 'start');
            assert.equal(fade.body.legacy_result, undefined);
            assert.equal((await runtime.getGroup('other/main')).params.amp, 0.125);
            assert.ok(requests.some(r => r.path === '/groups/other%2Fmain'));
            break;
        }
        default: {
            assert.ok(scenario.startsWith('extension-preview-'));
            const disposition = scenario.slice('extension-preview-'.length);
            const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
            const feedback = [];
            const browser = Object.create(SampleBrowser.prototype);
            browser._store = { runtime, state: { samples: [{ id: '42', synthdef_name: 'test' }] } };
            browser._panel = { webview: { postMessage: message => feedback.push(message) } };
            browser._choppingPlaybackVoice = null;
            await browser._playSampleFull('42');
            const create = requests.find(r => r.path === '/voices');
            assert.deepEqual(JSON.parse(create.body), { name: '_vibelang_chopping_preview',
                synth_name: 'test', group_path: 'main', polyphony: 1 });
            if (disposition === 'success') {
                assert.deepEqual(feedback, [{ type: 'playbackStarted', sampleId: '42' }]);
                const note = requests.find(r => r.path.endsWith('/note-on'));
                assert.deepEqual(JSON.parse(note.body), { note: 60, velocity: 0.7 });
                assert.equal((await runtime.getVoice('_vibelang_chopping_preview')).group_path, '37');
                assert.deepEqual(errors, []);
            } else {
                assert.equal(requests.some(r => r.path.endsWith('/note-on')), false);
                assert.deepEqual(feedback, []);
                assert.equal(browser._choppingPlaybackVoice, null);
                assert.equal(errors.length, 1);
                const detail = { missing: /HTTP 404:.*not found/, ambiguous: /HTTP 409:.*ambiguous/,
                    invalid: /HTTP 400:.*Invalid group metadata/,
                    late: /still unavailable; queued creation may still apply or may have failed/ }[disposition];
                assert.match(errors[0], detail);
            }
        }
    }
}

async function independentDurationScenario() {
    const positive = 'positive fade_beats is unsupported by parameter setters; use /fades for duration in beats, or omit it or use 0 for an immediate set; no parameter change queued';
    const negative = 'fade_beats must be finite and nonnegative; no parameter change queued';
    const transcript = [];
    async function checkpoint(phase) {
        process.stdout.write(JSON.stringify({ kind: 'duration-checkpoint', phase }) + '\n');
        const next = await responses.next();
        assert.equal(next.done, false);
        assert.deepEqual(JSON.parse(next.value), { kind: 'duration-checkpoint', phase });
    }
    const calls = [
        { method: 'setGroupParam', path: '/groups/set%20room%2Fmain/params/pan', param: 'pan',
            set: (value, timing) => runtime.setGroupParam('set room/main', 'pan', value, timing),
            get: () => runtime.getGroup('set room/main'), initial: -0.125, values: [-0.75, -0.5, 0.25, 0.625] },
        { method: 'setVoiceParam', path: '/voices/air%20lead/params/resonance', param: 'resonance',
            set: (value, timing) => runtime.setVoiceParam('air lead', 'resonance', value, timing),
            get: () => runtime.getVoice('air lead'), initial: 0.5, values: [0.125, 0.25, 0.625, 0.875] },
        { method: 'setEffectParam', path: '/effects/tap%2Fecho/params/mix', param: 'mix',
            set: (value, timing) => runtime.setEffectParam('tap/echo', 'mix', value, timing),
            get: () => runtime.getEffect('tap/echo'), initial: 0.5, values: [0.3125, 0.5625, 0.6875, 0.9375] },
    ];
    for (const call of calls) {
        const original = await call.get();
        assert.equal(original.params[call.param], call.initial);
        for (const [timing, status, code, message] of [[0.0625, 422, 'unsupported', positive],
            [-0.125, 400, 'bad_request', negative]]) {
            let observed;
            await assert.rejects(call.set(call.values[0], timing), error => {
                observed = error.message;
                assert.equal(observed, `HTTP ${status}: ${JSON.stringify({ error: code, message })}`);
                return true;
            });
            assert.deepEqual(JSON.parse(requests.at(-1).body), { value: call.values[0], fade_beats: timing });
            assert.equal(requests.at(-1).path, call.path);
            transcript.push({ method: call.method, path: call.path, error: observed });
            assert.deepEqual(await call.get(), original);
        }
        for (const timing of [NaN, Infinity, -Infinity]) {
            const count = requests.length;
            await assert.rejects(call.set(call.values[0], timing), { message: 'fadeBeats must be finite; no parameter change sent' });
            assert.equal(requests.length, count);
        }
        await checkpoint('local-rejection');
        let previous = call.initial;
        for (const [index, timing] of [undefined, null, +0, -0].entries()) {
            const value = call.values[index];
            assert.equal(await call.set(value, timing), undefined);
            assert.equal(requests.at(-1).path, call.path);
            const body = JSON.parse(requests.at(-1).body);
            assert.deepEqual(body, timing === undefined ? { value } : { value, fade_beats: timing === null ? null : 0 });
            assert.equal((await call.get()).params[call.param], previous, 'successful PUT is a queue receipt before processing');
            await checkpoint('apply');
            assert.equal((await call.get()).params[call.param], value);
            previous = value;
        }
    }
    assert.equal(transcript.length, 6);
    assert.equal(sourceAccesses, 0);
    assert.deepEqual(errors, []);
    process.stdout.write(JSON.stringify({ kind: 'done', requests: requests.length,
        transcript, localRejections: 9, immediateSets: 12, sourceAccesses }) + '\n');
}

async function durationSettersScenario() {
    const calls = [
        timing => runtime.setGroupParam('g/main', 'amp', 0.25, timing),
        timing => runtime.setVoiceParam('lead', 'cutoff', 263, timing),
        timing => runtime.setEffectParam('insert', 'cutoff', 487, timing),
    ];
    for (const call of calls) {
        await assert.rejects(call(4), /HTTP 422:.*positive fade_beats.*no parameter change queued/);
        await assert.rejects(call(-1.5), /HTTP 400:.*fade_beats must be finite and nonnegative/);
        for (const timing of [NaN, Infinity, -Infinity]) {
            const before = requests.length;
            await assert.rejects(call(timing), /fadeBeats must be finite; no parameter change sent/);
            assert.equal(requests.length, before, 'nonfinite JS must not serialize into null');
        }
        for (const timing of [undefined, null, 0]) await call(timing);
    }
    assert.equal(requests.length, 15);
}

async function main() {
    if (process.argv[2] === 'independent-duration') {
        await independentDurationScenario();
        return;
    }
    if (process.argv[2] === 'duration-setters') {
        await durationSettersScenario();
        assert.equal(sourceAccesses, 0);
        process.stdout.write(JSON.stringify({ kind: 'done', requests: requests.length, errors, sourceAccesses }) + '\n');
        return;
    }
    if (process.argv[2].startsWith('extension-')) {
        await extensionScenario(process.argv[2]);
        assert.equal(sourceAccesses, 0);
        process.stdout.write(JSON.stringify({ kind: 'done', requests: requests.length, errors, sourceAccesses }) + '\n');
        return;
    }
    switch (process.argv[2]) {
        case 'queued-creates': {
            const queued = await runtime.createVoice({ name: 'preview', synth_name: 'test', group_path: '1', params: { cutoff: 321 } });
            assert.deepEqual(queued, { operation: 'create_voice', id: '2', name: 'preview', state: 'queued', pending: true });
            assert.equal(queued.synth_name, undefined);
            const voice = await runtime.waitForVoice(queued.id);
            assert.equal(voice.name, 'preview');
            assert.equal(voice.params.cutoff, 321);
            await runtime.noteOn(voice.name, 60, 100);
            const loaded = await runtime.loadSample('fixture.wav', '42');
            assert.deepEqual(loaded, { operation: 'load_sample', id: '42', state: 'queued', pending: true });
            assert.equal(loaded.buffer_id, undefined);
            assert.equal(await runtime.getSample(loaded.id), null);
            assert.equal((await runtime.getSample(loaded.id)).path, 'fixture.wav');
            const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
            const browser = Object.create(SampleBrowser.prototype);
            const feedback = [];
            browser._store = { runtime, state: { samples: [{ id: '42', synthdef_name: 'test' }] } };
            browser._panel = { webview: { postMessage: message => feedback.push(message) } };
            browser._stopSamplePlayback = async () => {};
            const priorRequests = requests.length;
            await browser._playSampleFull('42');
            assert.equal(requests.length, priorRequests + 4);
            assert.deepEqual(feedback, [{ type: 'playbackStarted', sampleId: '42' }]);
            assert.equal(browser._choppingPlaybackVoice, '_vibelang_chopping_preview');
            assert.deepEqual(errors, []);
            break;
        }
        case 'unsupported-create-fields': {
            const before = await runtime.getVoices();
            for (const [fields, detail] of [
                [{ gain: 0.7 }, 'gain'],
                [{ sample: '42' }, 'sample'],
                [{ sfz: 'piano' }, 'sfz'],
                [{ sfz: 'piano', gain: 0.7, sample: '42' }, 'gain, sample, sfz'],
            ]) {
                await assert.rejects(runtime.createVoice({
                    name: 'rejected', synth_name: 'test', group_path: '1',
                    params: { amp: 0.25, cutoff: 321 }, ...fields,
                }), new RegExp('HTTP 422:.*Unsupported HTTP voice create fields: ' + detail + '; no creation queued'));
            }
            assert.deepEqual(await runtime.getVoices(), before);
            break;
        }
        case 'preview-create-fields': {
            const { SampleBrowser } = loadSource('views/sampleBrowser.ts');
            const variant = process.argv[3];
            const disposition = process.argv[4];
            const succeeds = disposition === 'main' || disposition === 'other-main-id';
            const selected = [];
            const creates = [];
            const createVoice = runtime.createVoice.bind(runtime);
            runtime.createVoice = async payload => {
                creates.push(payload);
                assert.deepEqual(payload, {
                    name: variant === 'full' ? '_vibelang_chopping_preview' : '_vibelang_sample_browser_test',
                    synth_name: 'test', group_path: 'main',
                    polyphony: variant === 'synth-pitch' || variant === 'sample-pitch' ? 8 : 1,
                });
                return createVoice(payload);
            };
            const browser = Object.create(SampleBrowser.prototype);
            browser._store = { runtime, state: {
                samples: [{ id: '42', synthdef_name: 'test', sample_rate: 48000, num_frames: 48000 }],
                synthdefs: [{ name: 'test' }],
            } };
            browser._panel = { webview: { postMessage: message => selected.push(message.type) } };
            browser._activeTestNotes = new Set();
            browser._testVoiceActive = false;
            browser._currentTestSynthdef = null;
            browser._choppingPlaybackVoice = null;
            switch (variant) {
                case 'sample': await browser._previewSample('42'); break;
                case 'synth': await browser._testSynthDef('test'); break;
                case 'synth-pitch': await browser._testSynthDefAtPitch('test', 64, false, true); break;
                case 'sample-pitch': await browser._testSampleAtPitch('42', 64, false, true); break;
                case 'full': await browser._playSampleFull('42'); break;
                default: throw new Error('unknown preview variant');
            }
            clearTimeout(browser._testNoteOffTimeout);
            clearTimeout(browser._testCleanupTimeout);
            assert.equal(creates.length, 1);
            if (succeeds) {
                const note = requests.find(request => request.path.endsWith('/note-on'));
                assert.ok(note, 'published preview must send a dependent note');
                assert.deepEqual(JSON.parse(note.body), {
                    note: variant.endsWith('-pitch') ? 64 : 60, velocity: 0.7,
                });
                const voice = await runtime.getVoice('2');
                assert.equal(voice.synth_name, 'test');
                assert.equal(voice.gain, 1, 'read model is authored amp, not preview velocity');
                assert.equal(voice.group_path, disposition === 'main' ? '37' : '7001');
                assert.deepEqual(voice.params, {});
                assert.ok(voice.active_notes.includes(variant.endsWith('-pitch') ? 64 : 60));
                assert.deepEqual(errors, []);
                assert.equal(browser._testVoiceActive, variant !== 'full');
                if (variant === 'full') assert.ok(selected.includes('playbackStarted'));
            } else {
                assert.equal(requests.length, 1);
                assert.equal(browser._testVoiceActive, false);
                assert.ok(!selected.includes('playbackStarted'));
                assert.equal(browser._choppingPlaybackVoice, null);
                assert.equal(browser._activeTestNotes.size, 0);
                assert.equal(errors.length, 1);
                const diagnostic = {
                    missing: /HTTP 404:.*Group 'main' not found/,
                    ambiguous: /HTTP 409:.*Group 'main' is ambiguous/,
                    invalid: /HTTP 400:.*Invalid group metadata/,
                }[disposition];
                assert.ok(diagnostic, 'explicit failure disposition');
                assert.match(errors[0], diagnostic);
            }
            break;
        }
        case 'unsupported-edits': {
            const before = await runtime.getVoice('v');
            await assert.rejects(runtime.updateVoice('v', { params: { cutoff: 321 }, gain: 0.5 }), /HTTP 422:.*gain; no edits queued/);
            assert.deepEqual(await runtime.getVoice('v'), before);
            await assert.rejects(runtime.updateTransport({ bpm: 130, quantization_beats: 8 }), /HTTP 422:.*quantization_beats; no edits queued/);
            await assert.rejects(runtime.updateSequence('s', { loop_beats: 32, clips: [] }), /HTTP 422:.*loop_beats, clips; no edits queued/);
            assert.equal((await runtime.getSequence('s')).loop_beats, 16);
            break;
        }
        case 'closed-creates':
            await assert.rejects(runtime.createVoice({ name: 'preview', synth_name: 'test', group_path: '1' }), /HTTP 503:.*closed/);
            await assert.rejects(runtime.loadSample('fixture.wav'), /HTTP 503:.*closed/);
            assert.equal(await runtime.getVoice('preview'), null);
            assert.equal((await runtime.getSamples()).length, 0);
            assert.equal((await runtime.getVoices()).length, 1);
            break;
        case 'edits':
            await editRoundtrip();
            break;
        case 'encoded':
            await editRoundtrip('drums/α β?#', 'notes/α β?#');
            assert.ok(requests.every(r => r.path.includes('%2F%CE%B1%20%CE%B2%3F%23')));
            break;
        case 'controls':
            for (const entity of ['Pattern', 'Melody']) {
                const name = entity === 'Pattern' ? 'p' : 'm';
                const get = () => runtime['get' + entity](name);
                for (const timing of [undefined, 0]) {
                    const before = await get();
                    await assert.rejects(runtime['start' + entity](name, 0.5), /HTTP 422:.*positive boundary scheduling is unsupported/);
                    assert.deepEqual(await get(), before);
                    assert.equal((await runtime['start' + entity](name, timing)).status.state, 'playing');
                    const playing = await get();
                    await assert.rejects(runtime['stop' + entity](name, 0.5), /HTTP 422:.*unsupported/);
                    assert.deepEqual(await get(), playing);
                    assert.equal((await runtime['stop' + entity](name, timing)).status.state, 'stopped');
                }
            }
            break;
        case 'rejections': {
            const beforeP = await runtime.getPattern('p');
            const beforeM = await runtime.getMelody('m');
            for (const [entity, name, payload, code] of [
                ['Pattern', 'p', { loop_beats: '8' }, 422],
                ['Pattern', 'p', { pattern_string: 'x...', events: [] }, 400],
                ['Pattern', 'p', { events: [{ beat: 0, typo: 1 }] }, 422],
                ['Melody', 'm', { lanes: ['C4 - . .'] }, 422],
                ['Melody', 'm', { events: [{ beat: 0, note: 'C4', duration: -1 }] }, 400],
                ['Melody', 'm', { events: [{ beat: 0, note: 'C4', frequency: 440 }] }, 422],
            ]) {
                await assert.rejects(runtime['update' + entity](name, payload), new RegExp('HTTP ' + code + ':'));
            }
            assert.deepEqual(await runtime.getPattern('p'), beforeP);
            assert.deepEqual(await runtime.getMelody('m'), beforeM);
            for (const entity of ['Pattern', 'Melody']) {
                for (const name of ['missing/α', '99999']) {
                    assert.equal(await runtime['get' + entity](name), null);
                    await assert.rejects(runtime['update' + entity](name, { loop_beats: 8 }), /HTTP 404:/);
                    await assert.rejects(runtime['start' + entity](name), /HTTP 404:/);
                    await assert.rejects(runtime['stop' + entity](name, 0), /HTTP 404:/);
                }
            }
            break;
        }
        case 'failures': {
            await assert.rejects(runtime.updatePattern('p', { loop_beats: 2, params: { cutoff: 123 } }), error => {
                assert.match(error.message, /HTTP 409:/);
                assert.match(error.message, /exceeds pattern length/);
                assert.match(error.message, /injected backend barrier failure/);
                assert.equal(error.mutation.receipt.state.details.outcome, 'partial');
                assert.equal(error.mutation.related_receipts.length, 1);
                assert.equal(error.mutation.related_receipts[0].state.details.outcome, 'rejected');
                assert.equal(error.location, '/receipts/' + error.mutation.receipt.attempt_id);
                return true;
            });
            assert.equal((await runtime.getPattern('p')).loop_beats, 4);
            // A partial no longer fences the runtime: the next edit is admitted
            // and applied, and the still-failing barrier surfaces its own error.
            await assert.rejects(runtime.updateMelody('m', { events: [] }), error => {
                assert.match(error.message, /HTTP 409:/);
                assert.match(error.message, /injected backend barrier failure/);
                assert.equal(error.mutation.receipt.state.details.outcome, 'partial');
                assert.equal(error.mutation.receipt.state.details.details.code, 'backend_sync_failed');
                assert.equal(error.mutation.receipt.state.details.details.fenced, false);
                assert.equal(error.mutation.related_receipts.length, 1);
                assert.equal(error.mutation.related_receipts[0].state.details.outcome, 'applied');
                assert.equal(error.location, '/receipts/' + error.mutation.receipt.attempt_id);
                return true;
            });
            assert.equal((await runtime.getMelody('m')).events.length, 0);
            assert.equal((await runtime.getPatterns()).length, 1);
            break;
        }
        case 'pattern-backend':
        case 'melody-backend': {
            const { pattern, melody } = editors();
            if (process.argv[2] === 'pattern-backend') {
                await pattern._handleMessage({ command: 'updateStep', laneIndex: 0, stepIndex: 0, velocity: 1, accent: false });
                assert.equal((await runtime.getPattern('p')).loop_beats, 8);
            } else {
                await melody._handleMessage({ command: 'updateGrid', grid: structuredClone(chord) });
                assert.equal((await runtime.getMelody('m')).events.length, 2);
            }
            assert.equal(errors.length, 1);
            for (const error of errors) assert.match(error, /Live .* edit failed: HTTP 409:.*injected backend barrier failure/);
            assert.equal(runtime.lastMutation.receipt.state.details.outcome, 'partial');
            assert.equal(runtime.lastMutation.related_receipts.length, 1);
            assert.equal(runtime.lastMutation.related_receipts[0].state.details.outcome, 'applied');
            await assert.rejects(runtime.updatePattern('p', { loop_beats: 16 }), error => {
                assert.match(error.message, /HTTP 409:/);
                assert.match(error.message, /injected backend barrier failure/);
                assert.equal(error.mutation.receipt.state.details.outcome, 'partial');
                assert.equal(error.mutation.receipt.state.details.details.code, 'backend_sync_failed');
                assert.equal(error.mutation.receipt.state.details.details.fenced, false);
                assert.equal(error.mutation.related_receipts.length, 1);
                assert.equal(error.mutation.related_receipts[0].state.details.outcome, 'applied');
                assert.equal(error.location, '/receipts/' + error.mutation.receipt.attempt_id);
                return true;
            });
            assert.equal((await runtime.getPattern('p')).loop_beats, 16);
            assert.equal((await runtime.getPatterns()).length, 1);
            assert.equal((await runtime.getMelodies()).length, 1);
            break;
        }
        case 'timeout': {
            assert.equal((await runtime.getPattern('p')).loop_beats, 4);
            await assert.rejects(runtime.updatePattern('p', { loop_beats: 8 }), /HTTP 202:.*queued mutation may still apply/);
            assert.equal((await runtime.getPattern('p')).loop_beats, 8);
            assert.equal((await runtime.getMelody('m')).loop_beats, 4);
            assert.equal((await runtime.getPatterns()).length, 1);
            break;
        }
        case 'unavailable': {
            await assert.rejects(runtime.startPattern('p'), /HTTP 503:/);
            await assert.rejects(runtime.updateMelody('m', { events: [] }), /HTTP 503:/);
            const { pattern, melody } = editors();
            await pattern._handleMessage({ command: 'updateStep', laneIndex: 0, stepIndex: 0, velocity: 1, accent: false });
            await melody._handleMessage({ command: 'updateGrid', grid: structuredClone(chord) });
            assert.equal(errors.length, 2);
            for (const error of errors) assert.match(error, /Live .* edit failed: HTTP 503:/);
            assert.equal((await runtime.getPattern('p')).loop_beats, 4);
            assert.equal((await runtime.getMelody('m')).loop_beats, 4);
            break;
        }
        default:
            throw new Error('unknown contract scenario');
    }
    assert.equal(sourceAccesses, 0, 'live operations must never save source');
    process.stdout.write(JSON.stringify({ kind: 'done', requests: requests.length, errors, sourceAccesses }) + '\n');
}
main().then(() => process.exit(0), error => {
    process.stdout.write(JSON.stringify({ kind: 'failure', error: error.stack }) + '\n');
    process.exit(1);
});
