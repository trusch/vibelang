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
    return new Response(response.body, { status: response.status, headers: response.headers });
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

async function main() {
    switch (process.argv[2]) {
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
                assert.match(error.message, /HTTP 500:/);
                assert.match(error.message, /exceeds pattern length/);
                assert.match(error.message, /injected backend barrier failure/);
                return true;
            });
            assert.equal((await runtime.getPattern('p')).loop_beats, 4);
            const { pattern, melody } = editors();
            await pattern._handleMessage({ command: 'updateStep', laneIndex: 0, stepIndex: 0, velocity: 1, accent: false });
            await melody._handleMessage({ command: 'updateGrid', grid: structuredClone(chord) });
            assert.equal(errors.length, 2);
            for (const error of errors) assert.match(error, /Live .* edit failed: HTTP 500:.*injected backend barrier failure/);
            // A failed barrier is not rollback: the actual GET still exposes the edits.
            assert.equal((await runtime.getPattern('p')).loop_beats, 8);
            assert.equal((await runtime.getMelody('m')).events.length, 2);
            break;
        }
        case 'timeout': {
            assert.equal((await runtime.getPattern('p')).loop_beats, 4);
            await assert.rejects(runtime.updatePattern('p', { loop_beats: 8 }), /HTTP 504:.*queued mutation may still apply/);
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
