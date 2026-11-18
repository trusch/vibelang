import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { test } from 'node:test';
import { AutomationLane, generateFadeCode, parseFadeCode } from './automationTypes';
import {
    generateEffectRackCode,
    vibe,
    WEBVIEW_VIBE_EMITTER_RUNTIME,
} from './sourceEmitters';

test('arrangement automation emits canonical scheduled Fade builders', () => {
    const lane: AutomationLane = {
        id: 'lane',
        target: { type: 'group', name: 'mix"bus', param: 'amp' },
        points: [
            { id: 'a', beat: 0, value: 0.25, curveType: 'linear' },
            { id: 'b', beat: 4, value: 0.75, curveType: 'smooth' },
        ],
        visible: true,
        color: '#fff',
        minValue: 0,
        maxValue: 2,
    };

    const code = generateFadeCode(lane);
    assert.match(code, /^sequence\("automation:group:mix\\"bus:amp"\)/);
    assert.match(code, /\.clip\(0\.00\.\.4\.00, fade\(/);
    assert.match(code, /\.on_group\("mix\\"bus"\)/);
    assert.match(code, /\.from\(0\.500\)/);
    assert.match(code, /\.to\(1\.500\)/);
    assert.match(code, /\.over\(4\.00\)/);
    assert.match(code, /\.curve\("linear"\)/);
    assert.match(code, /\.apply\(\)\)\n    \.start\(\);$/);
    assert.doesNotMatch(code, /(?:group|voice|effect)\([^)]*\)\.fade\(/);

    const parsed = parseFadeCode(code, lane.target);
    assert.deepEqual(parsed.map(point => [point.beat, point.value]), [[0, 0.5], [4, 1.5]]);
});

test('effect rack emits an Fx builder targeted through its registered property', () => {
    const code = generateEffectRackCode('room"verb', 'main/drums', [
        { name: 'mix', defaultValue: 1 },
        { name: 'size', defaultValue: 0.75 },
    ]);

    assert.equal(code, `{
    let inserted_effect = fx("main/drums:room\\"verb");
    inserted_effect.group_path = "main/drums";
    inserted_effect.synth("room\\"verb")
        .param("mix", 1.0)
        .param("size", 0.75)
        .apply();
}`);
    assert.doesNotMatch(code, new RegExp(['add', 'effect'].join('_')));
});

test('effect rack rejects non-finite numeric literals', () => {
    assert.throws(
        () => generateEffectRackCode('verb', 'main', [{ name: 'mix', defaultValue: Infinity }]),
        /must be finite/,
    );
});

test('operator emission folds scalar arithmetic and preserves strict NodeRef f64 literals', () => {
    assert.equal(vibe.multiply(vibe.f64(4), vibe.f64(1)).source, '4.0');
    assert.equal(
        vibe.multiply(vibe.expr('NodeRef', 'sin_osc_kr(4.0)'), vibe.f64(1)).source,
        '(sin_osc_kr(4.0) * 1.0)'
    );
});

test('webview emitter runtime is executable and matches strict literal/operator output', () => {
    const webviewVibe = Function(`${WEBVIEW_VIBE_EMITTER_RUNTIME}\nreturn vibe;`)();
    assert.equal(
        webviewVibe.member('SampleHandle', 'semitones', [webviewVibe.f64(-5)]),
        '.semitones(-5.0)'
    );
    assert.equal(
        webviewVibe.multiply(
            webviewVibe.expr('NodeRef', 'sin_osc_kr(4.0)'),
            webviewVibe.f64(1)
        ).source,
        '(sin_osc_kr(4.0) * 1.0)'
    );
});

test('host and webview UGen naming resolve every packaged callable rate to the manifest', () => {
    const webviewVibe = Function(`${WEBVIEW_VIBE_EMITTER_RUNTIME}\nreturn vibe;`)();
    const manifest = JSON.parse(fs.readFileSync(
        path.resolve(__dirname, '../../../api/public-api-manifest-v1.json'),
        'utf8'
    )) as {
        entries: Array<{
            registered_name: string;
            receiver: string | null;
            details: { type: string; callable?: boolean };
            overloads: Array<{ parameters: Array<{ accepted_types: string[] }> }>;
        }>;
    };
    const byName = new Map(manifest.entries.map(entry => [entry.registered_name, entry]));
    const directory = path.resolve(__dirname, '../../ugen_manifests');
    const ugens = fs.readdirSync(directory)
        .filter(file => file.endsWith('.json'))
        .flatMap(file => JSON.parse(fs.readFileSync(path.join(directory, file), 'utf8')) as Array<{
            name: string;
            rates: string[];
            inputs: unknown[];
        }>);
    let checked = 0;
    for (const ugen of ugens) {
        if (ugen.rates.some(rate => rate === 'demand' || rate === 'builder')) continue;
        for (const rate of ugen.rates.filter(rate => rate === 'ar' || rate === 'kr' || rate === 'ir')) {
            const name = vibe.ugenName(ugen.name, rate);
            assert.equal(webviewVibe.ugenName(ugen.name, rate), name);
            const entry = byName.get(name);
            assert.ok(entry, `${ugen.name} ${rate} resolved to missing ${name}`);
            assert.equal(entry.receiver, null);
            assert.equal(entry.details.type, 'ugen');
            assert.equal(entry.details.callable, true);
            assert.ok(entry.overloads.some(overload =>
                overload.parameters.length === ugen.inputs.length
                && overload.parameters.every(parameter => parameter.accepted_types.includes('Dynamic'))
            ), `${name} lacks the exact ${ugen.inputs.length}-argument Dynamic overload`);
            checked++;
        }
    }
    assert.equal(checked, 558);
});

// A cursor at the end of `text` in a fake TextDocument. The completion provider
// reads the cursor line through the real TextDocument.lineAt API (7f5a783e).
function documentAtEnd(text: string): [never, never] {
    const lines = text.split('\n');
    const position = { line: lines.length - 1, character: lines[lines.length - 1].length };
    const document = { getText: () => text, offsetAt: () => text.length, lineAt: (line: number) => ({ text: lines[line] }) };
    return [document as never, position as never];
}

test('noun editor providers render the selected v2 surface and retain v1', async () => {
    const modules = require('node:module') as { _load: (name: string, ...args: unknown[]) => unknown };
    const original = modules._load;
    class MarkdownString {
        constructor(public value = '') {}
        appendCodeblock(code: string): this { this.value += code; return this; }
        appendMarkdown(text: string): this { this.value += text; return this; }
    }
    const mock = {
        workspace: { workspaceFolders: undefined },
        CompletionItem: class { constructor(public label: string, public kind: unknown) {} },
        CompletionItemKind: { Function: 1, Keyword: 2, Value: 3, Module: 4, Constant: 5, Text: 6 },
        MarkdownString,
        SnippetString: class { constructor(public value: string) {} },
        Hover: class { constructor(public contents: MarkdownString) {} },
    };
    let loader: typeof import('./dataLoader');
    let completions: typeof import('../features/completion');
    let hovers: typeof import('../features/hover');
    try {
        modules._load = function (name, ...args) {
            return name === 'vscode' ? mock : original.call(this, name, ...args);
        };
        loader = require('./dataLoader');
        completions = require('../features/completion');
        hovers = require('../features/hover');
    } finally { modules._load = original; }
    const root = path.resolve(__dirname, '../..');
    loader!.DataLoader.clearCache();
    const v2 = '// vibe-api: 2\n';
    const rows = loader!.DataLoader.loadRhaiApi(root, v2);
    for (const [name, kind] of [['voice', 'Voice'], ['pattern', 'Pattern'], ['melody', 'Melody'], ['group', 'Group'], ['fade', 'Fade'], ['sequence', 'Sequence'], ['effect', 'Effect'], ['fx', 'Effect']]) {
        assert.ok(rows.some(row => row.name === name && !row.receiver && row.signature.endsWith(`-> ${kind}Handle`)));
    }
    for (const source of ['', 'let x = 1;\n// vibe-api: 2', '// vibe-api: 2\n// vibe-api: 2', '// vibe-api:2']) {
        const legacy = loader!.DataLoader.loadRhaiApi(root, source);
        assert.ok(legacy.some(row => row.name === 'fade' && row.signature === 'fade() -> Fade'));
        assert.ok(!legacy.some(row => row.language_version === 2));
    }
    const provider = new completions!.VibelangCompletionItemProvider(root);
    const items = await provider.provideCompletionItems(...documentAtEnd(v2), {} as never, {} as never);
    for (const name of ['voice', 'pattern', 'melody', 'group', 'fade', 'sequence', 'effect', 'fx']) {
        const item = items.find(item => item.label === name);
        assert.ok(item, name);
        assert.match((item.documentation as unknown as MarkdownString).value, /Handle/);
    }
    const group = items.find(item => item.label === 'group')!;
    assert.match((group.documentation as unknown as MarkdownString).value, /Fn.*-> GroupRef/);
    for (const expression of ['group("g")', 'group_ref("g")', 'group("g", || {})']) {
        const source = `${v2}${expression}.`;
        const methods = await provider.provideCompletionItems(...documentAtEnd(source), {} as never, {} as never);
        const bodies = methods.filter(item => item.label === 'body');
        assert.equal(bodies.length, 2);
        assert.ok(bodies.some(item => /i64/.test(item.detail!)));
        assert.ok(bodies.every(item => /string.*Fn/.test(item.detail!) && !/NativeCallContext/.test(item.detail!)));
    }
    const closure = `|| {
        let text = "escaped \\" ; , . })";
        let semi = ';';
        let multiline = \`first; , })
second\`;
        // ignored ; , . }) and let g = voice("fake");
        /* outer ; }) /* nested , . */ still ignored */
        group("nested", || { voice("v").synth("sine").apply(); });
    }`;
    const hoverProvider = new hovers!.VibelangHoverProvider(root);
    for (const [expression, expected] of [
        ['group("g", || {})', 'GroupRef'],
        ['group("g", || { voice("v").synth("sine").apply(); })', 'GroupRef'],
        [`group("g", ${closure})`, 'GroupRef'],
        [`group("g").body("first", ${closure})`, 'GroupHandle'],
        [`group("g").body("first", 1, ${closure}).apply()`, 'GroupRef'],
        [`group("g", ${closure})\n.body("extra", ${closure})`, 'GroupRef'],
        [`group_ref("g").body("extra", 2, ${closure})`, 'GroupRef'],
        [`group_builder("g").body("extra", ${closure})`, 'GroupBuilder'],
        [`define_group("g", ${closure})`, 'GroupRef'],
        ['group("semi; comma, dot. equals= braces})")', 'GroupHandle'],
    ]) {
        for (const bound of [false, true]) {
            const declaration = bound ? `const g =\n${expression};\n// let g = voice("fake");\n` : '';
            const prefix = `${v2}${declaration}${bound ? 'g' : expression}.`;
            const source = `${prefix}body`;
            assert.equal(loader!.DataLoader.resolveRhaiReceiver(rows, source, prefix.slice(0, -1)), expected, source);
            const methods = await provider.provideCompletionItems(...documentAtEnd(prefix), {} as never, {} as never);
            const bodies = methods.filter(item => item.label === 'body');
            assert.equal(bodies.length, 2, source);
            assert.ok(bodies.every(item => item.detail!.endsWith(`-> ${expected}`)), source);
            assert.ok(bodies.some(item => item.detail!.includes('i64')), source);
            const rendered = await hoverProvider.provideHover({
                getWordRangeAtPosition: () => ({ start: {} }),
                getText: (range: unknown) => range ? 'body' : source,
                offsetAt: () => prefix.length,
            } as never, {} as never, {} as never);
            assert.ok(rendered, source);
            const text = (rendered.contents as unknown as MarkdownString).value;
            assert.equal(text.split('-> ' + expected).length - 1, 2, source);
            assert.ok(!text.includes('NativeCallContext'), source);
        }
    }
    for (const [noun, kind] of [['voice', 'Voice'], ['pattern', 'Pattern'], ['melody', 'Melody'], ['group', 'Group'], ['fade', 'Fade'], ['sequence', 'Sequence'], ['effect', 'Effect'], ['fx', 'Effect']]) {
        for (const [suffix, result] of [['', 'Handle'], ['_ref', 'Ref'], ['_builder', 'Builder']]) {
            const name = noun === 'fx' && suffix ? `effect${suffix}` : `${noun}${suffix}`;
            assert.equal(loader!.DataLoader.resolveRhaiReceiver(rows, v2, `${name}("scope/unit;=,}")`), `${kind}${result}`);
            for (const args of ['', '"unit", 3, 4']) {
                assert.equal(loader!.DataLoader.resolveRhaiReceiver(rows, v2, `${name}(${args})`), undefined);
            }
        }
    }
    const effectSource = `${v2}effect("e").`;
    const effectMethods = await provider.provideCompletionItems(...documentAtEnd(effectSource), {} as never, {} as never);
    const params = effectMethods.filter(item => item.label === 'param');
    assert.equal(params.length, 2);
    assert.ok(params.some(item => item.detail!.endsWith('-> EffectHandle')));
    assert.ok(params.some(item => item.detail!.endsWith('-> ParamRouteBuilder')));
    const hover = new hovers!.VibelangHoverProvider(root);
    for (const [noun, kind] of [['voice', 'Voice'], ['pattern', 'Pattern'], ['melody', 'Melody'], ['group', 'Group'], ['fade', 'Fade'], ['sequence', 'Sequence'], ['effect', 'Effect']]) {
        for (const [suffix, result] of [['', 'Handle'], ['_ref', 'Ref'], ['_builder', 'Builder']]) {
            const source = `${v2}let h = ${noun}${suffix}("unit"); h.`;
            const methods = await provider.provideCompletionItems(...documentAtEnd(source), {} as never, {} as never);
            const terminal = methods.find(item => item.label === (suffix === '_ref' ? 'status' : 'apply'));
            assert.ok(terminal, `${kind}${result}`);
            if (suffix !== '_ref') { assert.match(terminal.detail!, new RegExp(`-> ${kind}Ref$`)); }
            if (noun === 'effect') { assert.ok(!methods.some(item => item.label === 'start')); }
            if (noun === 'sequence') { assert.ok(!methods.some(item => item.label === 'restart')); }
        }
        const prefix = `${v2}${noun}("unit").`;
        const rendered = await hover.provideHover({
            getWordRangeAtPosition: () => ({ start: {} }),
            getText: (range: unknown) => range ? 'apply' : `${prefix}apply`,
            offsetAt: () => prefix.length,
        } as never, {} as never, {} as never);
        assert.ok(rendered);
        assert.match((rendered.contents as unknown as MarkdownString).value, new RegExp(`-> ${kind}Ref`));
        assert.ok(!(rendered.contents as unknown as MarkdownString).value.includes('NativeCallContext'));
    }
    const result = await hover.provideHover({
        getWordRangeAtPosition: () => ({}),
        getText: (range: unknown) => range ? 'fx' : v2,
        offsetAt: () => v2.length,
    } as never, {} as never, {} as never);
    assert.ok(result);
    assert.match((result.contents as unknown as MarkdownString).value, /EffectHandle/);
    assert.match((result.contents as unknown as MarkdownString).value, /ONE cell/);
});
