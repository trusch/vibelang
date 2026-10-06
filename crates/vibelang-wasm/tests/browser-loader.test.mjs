import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

// Import the actual source as ESM without Parcel, dependencies, WASM or audio.
const source = await readFile(new URL('../../../landing-page/src/audio/vibelang-loader.js', import.meta.url), 'utf8');
const { createVibelangLoader } = await import(`data:text/javascript;base64,${Buffer.from(source).toString('base64')}`);

function harness() {
  const calls = [];
  const control = {
    syntax: { success: true, error: null },
    execution: {
      success: true, error: null, evaluated: true, delivery: 'queued', application: 'pending',
      groups: 1, voices: 2, patterns: 1, melodies: 0, tempo: 128
    },
    audioError: null,
    executeError: null,
    startError: null,
    resumeError: null,
    liveTempo: 128
  };
  let runtime;
  class Runtime {
    constructor() { runtime = this; calls.push('new'); this.ready = false; }
    static getSystemSynthdefs() { return [{ name: 'system', data: [1, 2] }]; }
    async init() { calls.push('init'); this.ready = true; }
    isInitialized() { return this.ready; }
    static checkSyntax(script) { calls.push(['syntax', script]); return control.syntax; }
    async execute(script) {
      calls.push(['execute', script]);
      if (control.executeError) throw control.executeError;
      const tempo = /set_tempo\((\d+)\)/.exec(script);
      if (control.execution.success && tempo) control.liveTempo = Number(tempo[1]);
      return control.execution;
    }
    async start() {
      calls.push('start');
      if (control.startError) throw control.startError;
    }
    async tick() { calls.push('tick'); }
    async stopAll() { calls.push('stop'); }
  }
  const audio = {
    async initSupersonic() {
      calls.push('audio-init');
      if (control.audioError) throw control.audioError;
    },
    async resumeAudio() {
      calls.push('resume');
      if (control.resumeError) throw control.resumeError;
    },
    async panic() { calls.push('panic'); }
  };
  const loader = createVibelangLoader({
    async loadWasm() { calls.push('wasm-import'); return { default: async () => calls.push('wasm-init'), VibelangRuntime: Runtime }; },
    async loadAudioBridge() { calls.push('audio-import'); return audio; },
    getBridge: () => ({ loadSynthdef: async (name, data) => calls.push(['load', name, [...data]]) }),
    requestFrame: callback => { calls.push(['frame', callback]); return 1; },
    cancelFrame: id => calls.push(['cancel', id])
  });
  return { loader, calls, control, get runtime() { return runtime; } };
}

const count = (calls, name) => calls.filter(call => (Array.isArray(call) ? call[0] : call) === name).length;

test('syntax mode never initializes audio, evaluates code, sends definitions or schedules ticks', async () => {
  const h = harness();
  await h.loader.initVibelang({ enableAudio: false });
  assert.deepEqual(await h.loader.compileScript('set_tempo(60);'), { success: true, error: null });
  assert.deepEqual(h.calls.map(call => Array.isArray(call) ? call[0] : call), ['wasm-import', 'wasm-init', 'new', 'syntax']);
  assert.equal(h.loader.isAudioEnabled(), false);
  assert.equal(h.loader.isPlaybackActive(), false);
});

test('Ctrl+B path during playback calls checkSyntax only and preserves live playback', async () => {
  const h = harness();
  await h.loader.initVibelang();
  assert.equal((await h.loader.executeScript('set_tempo(128);')).success, true);
  const before = h.calls.slice();
  const checked = await h.loader.compileScript('set_tempo(60); define_synthdef("changed").body(|| [1.0, 1.0]);');
  assert.deepEqual(checked, { success: true, error: null });
  assert.equal('stats' in checked, false);
  assert.deepEqual(h.calls.slice(before.length).map(call => call[0]), ['syntax']);
  assert.equal(h.loader.isPlaybackActive(), true);
  assert.equal(h.control.liveTempo, 128);
});

test('invalid syntax during playback reports failure without stopping, evaluating or delivering', async () => {
  const h = harness();
  await h.loader.initVibelang();
  await h.loader.executeScript('set_tempo(128);');
  h.control.syntax = { success: false, error: 'Unexpected token (line 2)' };
  const before = h.calls.length;
  assert.deepEqual(await h.loader.compileScript('set_tempo(;'), h.control.syntax);
  assert.equal(h.calls.length, before + 1);
  assert.equal(h.loader.isPlaybackActive(), true);
});

test('syntax mode can upgrade to audio without replacing the compiler/runtime', async () => {
  const h = harness();
  await h.loader.initVibelang({ enableAudio: false });
  await h.loader.compileScript('set_tempo(60);');
  assert.equal((await h.loader.initVibelang({ enableAudio: true })).audioEnabled, true);
  const result = await h.loader.executeScript('set_tempo(128);');
  assert.equal(result.success, true);
  assert.equal(count(h.calls, 'new'), 1);
  assert.equal(count(h.calls, 'wasm-init'), 1);
  assert.equal(count(h.calls, 'init'), 1);
  assert.equal(count(h.calls, 'start'), 1);
});

test('parse-only execution fails before resume, evaluation or transport start', async () => {
  const h = harness();
  await h.loader.initVibelang({ enableAudio: false });
  const result = await h.loader.executeScript('set_tempo(60);');
  assert.equal(result.success, false);
  assert.equal(result.evaluated, false);
  assert.equal(result.delivery, 'failed');
  assert.equal(result.application, 'not_requested');
  assert.equal(result.stats, null);
  for (const name of ['resume', 'execute', 'start', 'frame']) assert.equal(count(h.calls, name), 0);
});

test('audio initialization failure leaves syntax available, execution fails, later retry can succeed', async () => {
  const h = harness();
  h.control.audioError = new Error('audio unavailable');
  const init = await h.loader.initVibelang();
  assert.equal(init.audioEnabled, false);
  assert.equal(init.audioError, 'audio unavailable');
  assert.equal((await h.loader.compileScript('set_tempo(60);')).success, true);
  assert.equal((await h.loader.executeScript('set_tempo(60);')).success, false);
  assert.equal(count(h.calls, 'execute'), 0);
  h.control.audioError = null;
  assert.equal((await h.loader.initVibelang()).audioEnabled, true);
  assert.equal(count(h.calls, 'new'), 1);
});

test('runtime becoming unavailable fails without executing', async () => {
  const h = harness();
  await h.loader.initVibelang();
  h.runtime.ready = false;
  assert.equal((await h.loader.executeScript('set_tempo(60);')).success, false);
  assert.equal(count(h.calls, 'execute'), 0);
});

test('evaluation failure preserves not-requested delivery and does not start transport', async () => {
  const h = harness();
  await h.loader.initVibelang();
  h.control.execution = { ...h.control.execution, success: false, error: 'evaluation error', evaluated: false,
    delivery: 'not_requested', application: 'not_requested' };
  const result = await h.loader.executeScript('unknown_function();');
  assert.equal(result.error, 'evaluation error');
  assert.equal(result.evaluated, false);
  assert.equal(result.delivery, 'not_requested');
  assert.equal(result.stats, null);
  assert.equal(count(h.calls, 'start'), 0);
  assert.equal(count(h.calls, 'frame'), 0);
});

test('bridge/enqueue failure retains evaluated statistics without claiming application', async () => {
  for (const error of ['bridge rejection', 'closed runtime channel']) {
    const h = harness();
    await h.loader.initVibelang();
    h.control.execution = { ...h.control.execution, success: false, error, delivery: 'failed', application: 'not_requested' };
    const result = await h.loader.executeScript('set_tempo(128);');
    assert.equal(result.success, false);
    assert.equal(result.error, error);
    assert.equal(result.evaluated, true);
    assert.equal(result.stats.tempo, 128);
    assert.equal(result.delivery, 'failed');
    assert.equal(result.application, 'not_requested');
    assert.equal(count(h.calls, 'start'), 0);
    assert.equal(h.loader.isPlaybackActive(), false);
  }
});

test('failed hot reload keeps existing playback active', async () => {
  const h = harness();
  await h.loader.initVibelang();
  await h.loader.executeScript('set_tempo(128);');
  h.control.execution = { ...h.control.execution, success: false, error: 'delivery failed', delivery: 'failed', application: 'not_requested' };
  assert.equal((await h.loader.executeScript('set_tempo(60);')).success, false);
  assert.equal(h.loader.isPlaybackActive(), true);
  assert.equal(count(h.calls, 'start'), 1);
});

test('transport failure is reported separately while script remains queued and pending', async () => {
  const h = harness();
  await h.loader.initVibelang();
  h.control.startError = 'transport channel closed';
  const result = await h.loader.executeScript('set_tempo(128);');
  assert.equal(result.success, false);
  assert.equal(result.error, 'transport channel closed');
  assert.equal(result.evaluated, true);
  assert.equal(result.delivery, 'queued');
  assert.equal(result.application, 'pending');
  assert.equal(result.stats.voices, 2);
  assert.equal(h.loader.isPlaybackActive(), false);
  assert.equal(count(h.calls, 'frame'), 0);
});

test('resume or unexpected boundary rejection reports failure and never starts transport', async () => {
  for (const phase of ['resumeError', 'executeError']) {
    const h = harness();
    await h.loader.initVibelang();
    h.control[phase] = new Error(`${phase} failed`);
    const result = await h.loader.executeScript('set_tempo(128);');
    assert.equal(result.success, false);
    assert.match(result.error, /failed/);
    assert.equal(count(h.calls, 'start'), 0);
    assert.equal(count(h.calls, 'frame'), 0);
  }
});

test('successful execution acknowledges delivery and schedules ticks once without claiming application completion', async () => {
  const h = harness();
  await h.loader.initVibelang();
  const result = await h.loader.executeScript('set_tempo(128);');
  assert.equal(result.success, true);
  assert.equal(result.evaluated, true);
  assert.equal(result.delivery, 'queued');
  assert.equal(result.application, 'pending');
  assert.equal(result.stats.tempo, 128);
  await h.loader.executeScript('set_tempo(130);');
  assert.equal(count(h.calls, 'start'), 1);
  assert.equal(count(h.calls, 'frame'), 1);
});

test('stale generated APIs fail closed instead of falling back to live execution for syntax', async () => {
  const h = harness();
  await h.loader.initVibelang();
  h.runtime.constructor.checkSyntax = undefined;
  await assert.rejects(h.loader.compileScript('set_tempo(60);'), /freshly generated/);
  assert.equal(count(h.calls, 'execute'), 0);
  h.control.execution = { success: true, groups: 1, voices: 1, patterns: 0, melodies: 0, tempo: 120 };
  const result = await h.loader.executeScript('set_tempo(120);');
  assert.equal(result.success, false);
  assert.match(result.error, /freshly generated/);
  assert.equal(count(h.calls, 'start'), 0);
});
