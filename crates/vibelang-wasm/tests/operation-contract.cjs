// Native Rust passes genuine serialized parser/execution results from its real core queue.
// This exercises the exported loader and the exported Playground component without WASM/audio.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const readline = require('node:readline');
const ts = require('typescript');
console.log = console.warn = console.error = () => {};

async function main(config) {
    const root = path.resolve(__dirname, '../../..');
    const source = fs.readFileSync(path.join(root, 'landing-page/src/audio/vibelang-loader.js'), 'utf8');
    const { createVibelangLoader } = await import('data:text/javascript;base64,' + Buffer.from(source).toString('base64'));
    const calls = [];
    let executionIndex = 0;
    class Runtime {
        constructor() { this.ready = false; calls.push('construct'); }
        static getSystemSynthdefs() { calls.push('system-definitions'); return []; }
        static checkSyntax(script) {
            calls.push('syntax');
            assert.ok(Object.hasOwn(config.syntax, script), 'only actual native syntax results may be returned');
            return config.syntax[script];
        }
        async init() { calls.push('initialize-runtime'); this.ready = true; }
        isInitialized() { return this.ready; }
        async execute(script) {
            calls.push('execute');
            const execution = config.executions[executionIndex++];
            assert.ok(execution, 'unexpected live execution');
            assert.equal(script, execution.script, 'Compile must never evaluate its input');
            return execution.result;
        }
        async start() { calls.push('start'); }
        async stopAll() { calls.push('stop'); }
        async tick() { calls.push('tick'); }
    }
    const loader = createVibelangLoader({
        loadWasm: async () => ({ default: async () => calls.push('initialize-module'), VibelangRuntime: Runtime }),
        loadAudioBridge: async () => ({
            initSupersonic: async () => calls.push('initialize-audio'),
            resumeAudio: async () => calls.push('resume'),
            panic: async () => calls.push('panic'),
        }),
        getBridge: () => ({ loadSynthdef: async () => calls.push('load-synthdef') }),
        requestFrame: () => { calls.push('request-frame'); return 1; },
        cancelFrame: () => calls.push('cancel-frame'),
    });
    const executionResults = [];
    const execute = loader.executeScript;
    loader.executeScript = async script => {
        const result = await execute(script);
        executionResults.push(result);
        return result;
    };

    // Host adapters record hooks/elements and run the component's own handlers and effects.
    const states = [], refs = [], effects = [];
    let stateIndex, refIndex, effectIndex, pendingEffects;
    const react = {
        createElement: (type, props, ...children) => ({ type, props: { ...props, children } }),
        useState(initial) {
            const i = stateIndex++;
            if (!(i in states)) states[i] = typeof initial === 'function' ? initial() : initial;
            return [states[i], value => { states[i] = typeof value === 'function' ? value(states[i]) : value; }];
        },
        useRef(initial) {
            const i = refIndex++;
            if (!(i in refs)) refs[i] = { current: initial };
            return refs[i];
        },
        useCallback: callback => callback,
        useEffect(callback, deps) {
            const i = effectIndex++;
            const old = effects[i];
            if (!old || deps.some((dep, j) => dep !== old.deps[j])) {
                pendingEffects.push(() => {
                    old?.cleanup?.();
                    effects[i] = { deps, cleanup: callback() };
                });
            }
        },
    };
    const listeners = new Map();
    global.window = {
        // The plain playground route: no tour lesson is open.
        location: { hash: '#/playground' },
        history: { replaceState() {} },
        addEventListener: (event, callback) => listeners.set(event, callback),
        removeEventListener: (event, callback) => { if (listeners.get(event) === callback) listeners.delete(event); },
    };
    global.setInterval = () => 1;
    global.clearInterval = () => {};
    const leaves = new Map();
    function requireComponent(name) {
        if (name === 'react') return react;
        if (name.endsWith('.css')) return {};
        if (name === '../audio/vibelang-loader') return loader;
        if (name === '../data/tour') return { tour: { lessons: {}, order: [], chapters: [] } };
        if (name === '../audio/tour') {
            return {
                tourHref: id => '#/playground/tour/' + id,
                lessonFromHash: () => null,
                loadProgress: () => ({ done: [], drafts: {} }),
                saveProgress() {},
                lessonFiles: () => ({}),
                unmetChecks: () => [],
            };
        }
        if (name === '../hooks/useSoundPreview') return { useSoundPreview: () => ({ isPlaying: false, stopPreview() {} }) };
        if (name.startsWith('./playground/')) {
            if (!leaves.has(name)) leaves.set(name, function Leaf() {});
            return leaves.get(name);
        }
        throw new Error('unexpected component dependency: ' + name);
    }
    const file = path.join(root, 'landing-page/src/components/Playground.jsx');
    const compiled = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
        fileName: file,
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020,
            jsx: ts.JsxEmit.React, esModuleInterop: true },
    }).outputText;
    const mod = { exports: {} };
    new Function('require', 'module', 'exports', compiled)(requireComponent, mod, mod.exports);
    const Playground = mod.exports.default;
    assert.equal(typeof Playground, 'function');
    let tree;
    function render() {
        stateIndex = refIndex = effectIndex = 0;
        pendingEffects = [];
        tree = Playground({ theme: 'dark', onToggleTheme() {} });
        for (const effect of pendingEffects) effect();
    }
    function nodes(node = tree) {
        if (Array.isArray(node)) return node.flatMap(child => nodes(child));
        if (!node || typeof node !== 'object') return [];
        return [node, ...nodes(node.props?.children)];
    }
    function text(node = tree) {
        if (Array.isArray(node)) return node.map(child => text(child)).join(' ');
        if (!node || typeof node === 'boolean') return '';
        if (typeof node !== 'object') return String(node);
        return text(node.props?.children);
    }
    const find = predicate => { const node = nodes().find(predicate); assert.ok(node, 'actual component control must exist'); return node; };
    const editor = () => find(node => node.type === leaves.get('./playground/CodeEditor'));
    const compile = () => find(node => node.type === 'button' && node.props.title === 'Check syntax (Ctrl+B)');
    const playing = () => find(node => node.type === 'button' && node.props.className?.includes('play-btn')).props.className.includes('playing');
    const settle = () => new Promise(resolve => setImmediate(resolve));
    const setScript = script => { editor().props.onChange(script); render(); };
    render();
    await settle();
    render();
    assert.equal(compile().props.disabled, false, 'mount must load the actual exported loader');
    setScript(config.executions[0].script);
    await editor().props.onRun();
    render();
    assert.equal(executionResults[0].success, true);
    assert.equal(executionResults[0].evaluated, true);
    assert.equal(executionResults[0].delivery, 'queued');
    assert.equal(executionResults[0].application, 'pending');
    assert.ok(playing());
    assert.match(text(), /Script queued @ 137 BPM; application pending/);
    assert.doesNotMatch(text(), /application (complete|applied)/);

    if (config.scenario === 'failure') {
        setScript(config.executions[1].script);
        await editor().props.onRun();
        render();
        const native = config.executions[1].result;
        const result = executionResults[1];
        assert.equal(result.success, false);
        assert.equal(result.error, native.error);
        assert.equal(result.evaluated, native.evaluated);
        assert.equal(result.delivery, native.delivery);
        assert.equal(result.application, 'not_requested');
        assert.equal(result.stats === null, !native.evaluated);
        assert.ok(text().includes(native.error), 'the actual Run UI must show the complete native delivery error');
        assert.ok(playing(), 'rejected hot reload must preserve prior playback state');
        assert.equal(calls.filter(c => c === 'start').length, 1);
        const tempo = find(node => node.props.className === 'tempo-value');
        assert.match(text(tempo), /137/, 'failed evaluation/delivery must not replace last queued statistics');
    }

    // After runtime initialization and Run, Compile button and Ctrl/Cmd+B remain parser-only.
    for (const [script, syntax] of Object.entries(config.syntax)) {
        setScript(script);
        const before = calls.length;
        await compile().props.onClick();
        render();
        assert.deepEqual(calls.slice(before), ['syntax']);
        assert.equal(executionIndex, config.executions.length);
        assert.ok(playing());
        assert.ok(compile().props.className.includes(syntax.success ? 'success' : 'error'));
        let prevented = false;
        const beforeKey = calls.length;
        listeners.get('keydown')({ key: 'b', ctrlKey: true, metaKey: false,
            preventDefault() { prevented = true; } });
        await settle();
        render();
        assert.ok(prevented);
        assert.deepEqual(calls.slice(beforeKey), ['syntax']);
        const beforeMac = calls.length;
        listeners.get('keydown')({ key: 'b', ctrlKey: false, metaKey: true, preventDefault() {} });
        await settle();
        render();
        assert.deepEqual(calls.slice(beforeMac), ['syntax']);
        if (syntax.success) assert.match(text(), /Syntax valid/);
        else assert.ok(text().includes(syntax.error));
        assert.match(text(find(node => node.props.className === 'tempo-value')), /137/);
    }
    for (const effect of effects) effect?.cleanup?.();
    process.stdout.write(JSON.stringify({ success: true, executions: executionIndex,
        syntaxCalls: calls.filter(c => c === 'syntax').length, calls }) + '\n');
}
const input = readline.createInterface({ input: process.stdin });
input.once('line', line => {
    input.close();
    main(JSON.parse(line)).then(() => process.exit(0), error => {
        process.stdout.write(JSON.stringify({ success: false, error: error.stack }) + '\n');
        process.exit(1);
    });
});
