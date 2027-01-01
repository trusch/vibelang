const assert = require('node:assert/strict');
const path = require('node:path');
const { VibelangEngine, VibelangRuntime } = require(path.resolve(process.argv[2]));

const acidOld = 'import "stdlib/bass/acid/acid_303_classic.vibe" as old;';
const acidNew = 'import "stdlib/bass/acid/acid_classic.vibe" as acid;';
const fxOld = 'import "stdlib/effects/filters/moog_filter.vibe" as old_fx;';
const fxNew = 'import "stdlib/effects/filters/ladder_lowpass_24.vibe" as filter;';
const oldSelectors = 'let bass = voice("bass").on("acid_303_classic"); let wet = fx("wet").synth("moog_filter").apply();';
const newSelectors = 'let bass = voice("bass").synth("acid_classic"); let wet = fx("wet").synth("ladder_lowpass_24").apply();';
const routes = `
    define_synthdef("gear_cv", |b| b.output_kr("out").body(|| [dc_kr(1.0)]));
    let modulator = voice("mod").synth("gear_cv");
    bass.param("cutoff").modulate_by(modulator, "out");
    wet.param("cutoff").modulate_by(modulator, "out");
    bass.output("out").to_param_audio(voice("other").synth("acid_classic"), "cutoff");
`;
const indexes = 'import "stdlib/bass/index.vibe"; import "stdlib/effects/filters/index.vibe";';
const canonicalNames = ['acid_classic', 'ladder_lowpass_24'];
const oldNames = ['acid_303_classic', 'moog_filter'];

const engine = new VibelangEngine();
const originalWarn = console.warn;
let warnings = [];
console.warn = (...args) => {
    if (args.some(arg => String(arg).includes('Deprecated stdlib'))) warnings.push(args);
    else originalWarn(...args);
};

function execute(source, options = {}) {
    warnings = [];
    if (!options.retain) engine.clearSynthdefs();
    const result = options.files
        ? engine.executeProject({ 'main.vibe': source, ...options.files }, 'main.vibe')
        : engine.execute(source);
    assert.equal(result.success, true, result.error);
    assert.equal(warnings.length, options.warnings, JSON.stringify(warnings));
    const [acid, filter] = options.names || canonicalNames;
    assert.ok(result.summary['voice:bass'].startsWith(`synth=${acid} `), JSON.stringify(result.summary));
    assert.ok(result.summary['effect:wet'].startsWith(`synth=${filter} `), JSON.stringify(result.summary));
    return new Map(engine.getSynthdefs().map(({ name, data }) => [name, Buffer.from(data)]));
}

const compiled = execute(acidNew + fxNew + newSelectors + routes, { warnings: 0 });
for (const [imports, selectors, warningCount] of [
    [acidOld + fxOld, oldSelectors, 4],
    [acidNew + fxNew, oldSelectors, 2],
    [acidOld + fxOld, newSelectors, 2],
    [acidNew + acidOld + acidOld + fxOld + fxNew, oldSelectors, 4],
    [indexes + acidOld + fxOld, oldSelectors, 4],
    [indexes, newSelectors, 0],
    [indexes, oldSelectors, 2],
    ['import "stdlib:bass/acid/acid_303_classic"; import "effects/filters/moog_filter";', oldSelectors, 4],
]) {
    const defs = execute(imports + selectors + routes, { warnings: warningCount });
    for (const name of canonicalNames) assert.deepEqual(defs.get(name), compiled.get(name));
    for (const name of oldNames) assert.ok(!defs.has(name), name);
}

execute('import "parts/track.vibe";' + oldSelectors, {
    files: { 'parts/track.vibe': acidOld + fxOld },
    warnings: 4,
});
execute(acidOld + fxOld + oldSelectors, { retain: true, warnings: 4 });
execute(acidOld + fxOld + oldSelectors, {
    files: { 'stdlib/bass/acid/acid_303_classic.vibe': 'throw "explicit stdlib import uses embedded modules";' },
    warnings: 4,
});

const userSynth = name => `define_synthdef("${name}").param("freq", 300.0).body(|freq| sin_osc_ar(freq));`;
const userFx = name => `define_fx("${name}").param("mix", 0.6).body(|input, mix| [input[0] * mix, input[1] * mix]);`;
execute(acidNew + fxNew + userSynth('acid_classic') + userFx('ladder_lowpass_24') + oldSelectors, {
    names: oldNames,
    warnings: 0,
});
execute('import "bass/acid/acid_303_classic.vibe";' + fxNew + userFx('moog_filter') + oldSelectors, {
    files: { 'bass/acid/acid_303_classic.vibe': userSynth('acid_303_classic') },
    names: oldNames,
    warnings: 0,
});
execute(acidNew + fxNew + oldSelectors, { retain: true, names: oldNames, warnings: 0 });

async function live() {
    const uploads = [];
    const osc = [];
    globalThis.vibelangBridge = {
        isReady: () => true,
        getSampleRate: () => 48000,
        loadSynthdef: async (name, data) => uploads.push([name, Buffer.from(data)]),
        sendOsc: async (address, args) => osc.push([address, args]),
    };
    const runtime = new VibelangRuntime();
    await runtime.init();
    uploads.length = 0;
    warnings = [];

    const result = await runtime.execute(acidNew + acidOld + fxOld + fxNew + oldSelectors + 'bass.run();');
    assert.equal(result.success, true, result.error);
    assert.equal(result.delivery, 'queued');
    await runtime.tick();
    assert.equal(warnings.length, 4);
    const selected = uploads.filter(([name]) => canonicalNames.includes(name));
    assert.deepEqual(selected.map(([name]) => name).sort(), canonicalNames);
    for (const [name, bytes] of selected) assert.deepEqual(bytes, compiled.get(name));
    assert.ok(!uploads.some(([name]) => oldNames.includes(name)));
    const creates = osc.filter(([address]) => address === '/s_new').map(([, args]) => args[0]);
    for (const name of canonicalNames) assert.ok(creates.includes(name), JSON.stringify(creates));

    const v2 = '// vibe-api: 2\n' + acidOld + fxOld + oldSelectors;
    assert.equal(engine.execute(v2).success, false);
    assert.equal((await runtime.execute(v2)).success, false);
}

live().then(() => {
    console.warn = originalWarn;
    console.log('WASM evaluator and runtime stdlib compatibility passed');
}).catch(error => {
    console.warn = originalWarn;
    console.error(error);
    process.exitCode = 1;
});
