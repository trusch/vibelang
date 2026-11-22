// Autocomplete data processed from rhai-api.json, StdlibDocs, and UGenDocs
// This file provides all completions for the playground editor

import { stdlibData, stdlibCategories } from '../generated/StdlibDocs';
import { ugenData } from '../generated/UGenDocs';

// Top-level functions (not methods)
export const functions = [
  // Global/Transport
  { name: 'set_tempo', signature: 'set_tempo(bpm: float)', description: 'Set the global tempo in BPM', category: 'global', insertText: 'set_tempo(${1:120})' },
  { name: 'get_tempo', signature: 'get_tempo() -> float', description: 'Get the current tempo', category: 'global', insertText: 'get_tempo()' },
  { name: 'set_time_signature', signature: 'set_time_signature(num: int, denom: int)', description: 'Set the time signature', category: 'global', insertText: 'set_time_signature(${1:4}, ${2:4})' },
  { name: 'set_quantization', signature: 'set_quantization(beats: float | int)', description: 'Set global quantization in numeric beats.', category: 'utility', insertText: 'set_quantization(${1:4})' },
  { name: 'get_current_bar', signature: 'get_current_bar() -> int', description: 'Get current bar number', category: 'global', insertText: 'get_current_bar()' },

  // Definition
  { name: 'define_synthdef', signature: 'define_synthdef(name: string)', description: 'Define a new synthesizer', category: 'definition', insertText: 'define_synthdef("${1:name}")\n    .param("freq", 440.0)\n    .param("amp", 0.5)\n    .body(|freq, amp| {\n        ${2:// DSP code}\n    })' },
  { name: 'define_fx', signature: 'define_fx(name: string)', description: 'Define an effect processor', category: 'definition', insertText: 'define_fx("${1:name}")\n    .param("mix", 0.5)\n    .body(|input, mix| {\n        ${2:// Effect code}\n    })' },
  { name: 'define_group', signature: 'define_group(name: string, body: fn)', description: 'Define a mixer group', category: 'definition', insertText: 'group("${1:name}").body(|| {\n    ${2:// Group contents}\n})' },

  // Builders
  { name: 'voice', signature: 'voice(name: string) -> Voice', description: 'Create a voice builder', category: 'builder', insertText: 'voice("${1:name}").synth("${2:synthdef}").gain(db(-6))' },
  { name: 'pattern', signature: 'pattern(name: string) -> Pattern', description: 'Create a rhythmic pattern', category: 'builder', insertText: 'pattern("${1:name}")\n    .on(${2:voice})\n    .step("${3:x... x... x... x...}")\n    .start()' },
  { name: 'melody', signature: 'melody(name: string) -> Melody', description: 'Create a melodic sequence', category: 'builder', insertText: 'melody("${1:name}")\n    .on(${2:voice})\n    .notes("${3:C4 E4 G4 C5}")\n    .start()' },
  { name: 'sequence', signature: 'sequence(name: string) -> Sequence', description: 'Create an arrangement sequence', category: 'builder', insertText: 'sequence("${1:name}")\n    .loop_bars(${2:8})\n    .clip(0..bars(${3:4}), ${4:pattern})\n    .start()' },
  { name: 'fade', signature: 'fade(name: string) -> FadeBuilder', description: 'Create a parameter fade', category: 'builder', insertText: 'fade("${1:name}")\n    .on_group("${2:group}")\n    .param("amp")\n    .from(${3:0})\n    .to(${4:1})\n    .over_bars(${5:4})\n    .start()' },
  { name: 'fx', signature: 'fx(name: string) -> Fx', description: 'Create an effect in current group', category: 'builder', insertText: 'fx("${1:name}")\n    .synth("${2:effect}")\n    .param("${3:mix}", ${4:0.5})\n    .apply()' },

  // Loading
  { name: 'sample', signature: 'sample(name: string, path: string)', description: 'Author a sample reference; browser loading and audio delivery depend on runtime support', category: 'loading', insertText: 'sample("${1:name}", "${2:path/to/sample.wav}")' },

  // Getters
  { name: 'group', signature: 'group(name: string) -> GroupHandle', description: 'Get a group handle by name', category: 'getter', insertText: 'group("${1:name}")' },

  { name: 'chord', signature: 'chord(name: string, octave?: int) -> Array', description: 'Chord name and optional octave; returns MIDI notes', category: 'utility', insertText: 'chord("${1:Cmaj7}", ${2:4})' },
  { name: 'scale', signature: 'scale(root: string, scale_type: string, octave?: int) -> Array', description: 'Root without octave suffix; optional octave defaults to 4', category: 'utility', insertText: 'scale("${1:C}", "${2:minor}", ${3:4})' },

  // Utility
  { name: 'db', signature: 'db(value: float) -> float', description: 'Convert decibels to amplitude', category: 'utility', insertText: 'db(${1:-6})' },
  { name: 'note', signature: 'note(name: string) -> int', description: 'Parse a note name into a MIDI note number.', category: 'utility', insertText: 'note("${1:C4}")' },
  { name: 'bars', signature: 'bars(count: float | int) -> float', description: 'Convert bars to beats using the authored time signature.', category: 'utility', insertText: 'bars(${1:4})' },
  { name: 'exit', signature: 'exit()', description: 'Exit the program', category: 'utility', insertText: 'exit()' },
  { name: 'envelope', signature: 'envelope() -> EnvelopeBuilder', description: 'Create an envelope builder', category: 'dsp', insertText: 'envelope()\n    .${1:perc}(${2:0.01}, ${3:0.3})\n    .cleanup_on_finish()\n    .build()' },

  // DSP Helpers
  { name: 'mix', signature: 'mix(signals: Array) -> NodeRef', description: 'Mix/sum signals', category: 'dsp', insertText: 'mix([${1:sig1}, ${2:sig2}])' },
  { name: 'sum', signature: 'sum(signals: Array) -> NodeRef', description: 'Sum signals', category: 'dsp', insertText: 'sum([${1:sig1}, ${2:sig2}])' },
  { name: 'dup', signature: 'dup(signal: NodeRef, count: int) -> Array', description: 'Duplicate signal', category: 'dsp', insertText: 'dup(${1:signal}, ${2:2})' },
  { name: 'sound_in', signature: 'sound_in(channels: int) -> Array', description: 'Read from audio input', category: 'dsp', insertText: 'sound_in(${1:2})' },
  { name: 'env_perc', signature: 'env_perc(attack: float, release: float)', description: 'Percussive envelope spec', category: 'dsp', insertText: 'env_perc(${1:0.01}, ${2:0.3})' },
  { name: 'env_adsr', signature: 'env_adsr(a: float, d: float, s: float, r: float)', description: 'ADSR envelope spec', category: 'dsp', insertText: 'env_adsr(${1:0.01}, ${2:0.1}, ${3:0.7}, ${4:0.5})' },
  { name: 'env_asr', signature: 'env_asr(attack: float, sustain: float, release: float)', description: 'ASR envelope spec', category: 'dsp', insertText: 'env_asr(${1:0.1}, ${2:1.0}, ${3:0.5})' },
  { name: 'detune_spread', signature: 'detune_spread(voices: int, amount: float) -> Array', description: 'Generate detune values for unison', category: 'dsp', insertText: 'detune_spread(${1:5}, ${2:0.01})' },

  // Signal math
  { name: 'tanh', signature: 'tanh(signal) -> NodeRef', description: 'Soft saturation', category: 'math', insertText: 'tanh(${1:signal})' },
  { name: 'abs', signature: 'abs(signal) -> NodeRef', description: 'Absolute value', category: 'math', insertText: 'abs(${1:signal})' },
  { name: 'clip', signature: 'clip(signal, lo, hi) -> NodeRef', description: 'Hard clip signal', category: 'math', insertText: 'clip(${1:signal}, ${2:-1}, ${3:1})' },
  { name: 'fold', signature: 'fold(signal, lo, hi) -> NodeRef', description: 'Wave fold signal', category: 'math', insertText: 'fold(${1:signal}, ${2:-1}, ${3:1})' },
  { name: 'wrap', signature: 'wrap(signal, lo, hi) -> NodeRef', description: 'Wrap signal in range', category: 'math', insertText: 'wrap(${1:signal}, ${2:0}, ${3:1})' },
  { name: 'lerp', signature: 'lerp(a, b, t) -> NodeRef', description: 'Linear interpolation', category: 'math', insertText: 'lerp(${1:a}, ${2:b}, ${3:t})' },
  { name: 'min', signature: 'min(a, b) -> NodeRef', description: 'Minimum of two values', category: 'math', insertText: 'min(${1:a}, ${2:b})' },
  { name: 'max', signature: 'max(a, b) -> NodeRef', description: 'Maximum of two values', category: 'math', insertText: 'max(${1:a}, ${2:b})' },
  { name: 'pow', signature: 'pow(signal, exp) -> NodeRef', description: 'Raise to power', category: 'math', insertText: 'pow(${1:signal}, ${2:2})' },
];

// Methods (after dot)
export const methods = [
  // Voice methods
  { name: 'synth', signature: '.synth(name: string) -> Self', description: 'Set the synthdef to use', context: ['Voice', 'Fx'], insertText: 'synth("${1:name}")' },
  { name: 'on', signature: '.on(source) -> Self', description: 'Set the voice/sample/SFZ to use', context: ['Voice', 'Pattern', 'Melody'], insertText: 'on(${1:source})' },
  { name: 'poly', signature: '.poly(count: int) -> Voice', description: 'Set polyphony', context: ['Voice'], insertText: 'poly(${1:4})' },
  { name: 'gain', signature: '.gain(value: float) -> Self', description: 'Set volume/gain', context: ['Voice', 'GroupHandle'], insertText: 'gain(db(${1:-6}))' },
  { name: 'set_param', signature: '.set_param(name: string, value: float) -> Self', description: 'Set a parameter value', context: ['Voice', 'Pattern'], insertText: 'set_param("${1:param}", ${2:value})' },
  { name: 'mute', signature: '.mute() -> Self', description: 'Mute the voice/group', context: ['Voice', 'GroupHandle'], insertText: 'mute()' },
  { name: 'unmute', signature: '.unmute() -> GroupHandle', description: 'Clear authored mute state', context: ['GroupHandle'], insertText: 'unmute()' },
  { name: 'solo', signature: '.solo() -> Voice', description: 'Enable authored solo state', context: ['Voice'], insertText: 'solo()' },
  { name: 'solo', signature: '.solo(enabled: bool) -> GroupHandle', description: 'Set authored solo state', context: ['GroupHandle'], insertText: 'solo(${1:true})' },
  { name: 'stop', signature: '.stop() -> Self', description: 'Stop playback', context: ['Pattern', 'Melody', 'Sequence'], insertText: 'stop()' },
  { name: 'run', signature: '.run() -> Voice', description: 'Run voice continuously', context: ['Voice'], insertText: 'run()' },
  { name: 'group', signature: '.group(name: string) -> Voice', description: 'Set voice mixer group', context: ['Voice'], insertText: 'group("${1:name}")' },

  // Pattern/Melody methods
  { name: 'step', signature: '.step(pattern: string) -> Self', description: 'Set step pattern string', context: ['Pattern'], insertText: 'step("${1:x... x... x... x...}")' },
  { name: 'euclid', signature: '.euclid(hits: int, steps: int) -> Pattern', description: 'Generate Euclidean rhythm', context: ['Pattern'], insertText: 'euclid(${1:5}, ${2:8})' },
  { name: 'len', signature: '.len(beats: float) -> Self', description: 'Set loop length in beats', context: ['Pattern', 'Melody'], insertText: 'len(${1:4.0})' },
  { name: 'swing', signature: '.swing(amount: float) -> Self', description: 'Add swing timing', context: ['Pattern', 'Melody'], insertText: 'swing(${1:0.3})' },
  { name: 'start', signature: '.start() -> Self', description: 'Start playback', context: ['Pattern', 'Melody', 'Sequence', 'FadeBuilder'], insertText: 'start()' },
  { name: 'apply', signature: '.apply() -> Self', description: 'Register without starting', context: ['Pattern', 'Melody', 'Sequence', 'Fx', 'FadeBuilder', 'Voice', 'RecordHandle'], insertText: 'apply()' },
  { name: 'launch', signature: '.launch()', description: 'Ensure playing (idempotent)', context: ['Pattern', 'Melody'], insertText: 'launch()' },
  { name: 'is_playing', signature: '.is_playing() -> bool', description: 'Check if playing', context: ['Pattern', 'Melody', 'Sequence'], insertText: 'is_playing()' },

  // Melody-specific
  { name: 'notes', signature: '.notes(notes: string | Array) -> Melody', description: 'Set the notes to play', context: ['Melody'], insertText: 'notes("${1:C4 E4 G4 C5}")' },
  { name: 'scale', signature: '.scale(name: string) -> Melody', description: 'Set the scale', context: ['Melody'], insertText: 'scale("${1:minor}")' },
  { name: 'root', signature: '.root(note: string) -> Melody', description: 'Set root note', context: ['Melody'], insertText: 'root("${1:E}")' },
  { name: 'gate_ratio', signature: '.gate_ratio(ratio: float) -> Melody', description: 'Play each note for this fraction of its slot', context: ['Melody'], insertText: 'gate_ratio(${1:0.5})' },
  { name: 'gate', signature: '.gate(signal) -> EnvelopeBuilder', description: 'Set the envelope gate signal', context: ['EnvelopeBuilder'], insertText: 'gate(${1:gate})' },
  { name: 'transpose', signature: '.transpose(semitones: int) -> Melody', description: 'Transpose by semitones', context: ['Melody'], insertText: 'transpose(${1:12})' },

  // Sequence methods
  { name: 'loop_bars', signature: '.loop_bars(bars: float) -> Sequence', description: 'Set loop length in bars', context: ['Sequence'], insertText: 'loop_bars(${1:8})' },
  { name: 'loop_beats', signature: '.loop_beats(beats: float) -> Sequence', description: 'Set loop length in beats', context: ['Sequence'], insertText: 'loop_beats(${1:16})' },
  { name: 'clip', signature: '.clip(range: Range, source) -> Sequence', description: 'Add a looping clip', context: ['Sequence'], insertText: 'clip(${1:0}..bars(${2:4}), ${3:pattern})' },

  // Fade methods
  { name: 'on_group', signature: '.on_group(name: string) -> FadeBuilder', description: 'Target a group', context: ['FadeBuilder'], insertText: 'on_group("${1:name}")' },
  { name: 'on_voice', signature: '.on_voice(name: string) -> FadeBuilder', description: 'Target a voice', context: ['FadeBuilder'], insertText: 'on_voice("${1:name}")' },
  { name: 'on_effect', signature: '.on_effect(name: string) -> FadeBuilder', description: 'Target an effect', context: ['FadeBuilder'], insertText: 'on_effect("${1:name}")' },
  { name: 'param', signature: '.param(name: string, value?: float) -> Self', description: 'Set parameter to fade', context: ['FadeBuilder', 'Fx', 'SynthdefBuilder'], insertText: 'param("${1:amp}")' },
  { name: 'from', signature: '.from(value: float) -> FadeBuilder', description: 'Set start value', context: ['FadeBuilder'], insertText: 'from(${1:0})' },
  { name: 'to', signature: '.to(value: float) -> Self', description: 'Set target value', context: ['FadeBuilder'], insertText: 'to(${1:1})' },
  { name: 'over', signature: '.over(duration) -> Self', description: 'Set fade duration', context: ['FadeBuilder'], insertText: 'over(${1:4.0})' },
  { name: 'over_bars', signature: '.over_bars(bars: float) -> FadeBuilder', description: 'Set duration in bars', context: ['FadeBuilder'], insertText: 'over_bars(${1:4})' },

  // Synthdef/Fx builder
  { name: 'body', signature: '.body(closure: fn) -> ()', description: 'Set DSP processing body', context: ['SynthdefBuilder', 'FxBuilder'], insertText: 'body(|${1:freq}, ${2:amp}| {\n    ${3:// DSP code}\n})' },

  // Envelope builder
  { name: 'perc', signature: '.perc(attack: float, release: float)', description: 'Percussive envelope', context: ['EnvelopeBuilder'], insertText: 'perc(${1:0.01}, ${2:0.3})' },
  { name: 'adsr', signature: '.adsr(a, d, s, r)', description: 'ADSR envelope', context: ['EnvelopeBuilder'], insertText: 'adsr(${1:0.01}, ${2:0.1}, ${3:0.7}, ${4:0.5})' },
  { name: 'asr', signature: '.asr(attack, sustain, release)', description: 'ASR envelope', context: ['EnvelopeBuilder'], insertText: 'asr(${1:0.1}, ${2:1.0}, ${3:0.5})' },
  { name: 'attack', signature: '.attack(time: float) -> EnvelopeBuilder', description: 'Set attack time', context: ['EnvelopeBuilder'], insertText: 'attack(${1:0.01})' },
  { name: 'decay', signature: '.decay(time: float) -> EnvelopeBuilder', description: 'Set decay time', context: ['EnvelopeBuilder'], insertText: 'decay(${1:0.1})' },
  { name: 'sustain', signature: '.sustain(level: float) -> EnvelopeBuilder', description: 'Set sustain level', context: ['EnvelopeBuilder'], insertText: 'sustain(${1:0.7})' },
  { name: 'release', signature: '.release(time: float) -> EnvelopeBuilder', description: 'Set release time', context: ['EnvelopeBuilder'], insertText: 'release(${1:0.5})' },
  { name: 'cleanup_on_finish', signature: '.cleanup_on_finish() -> EnvelopeBuilder', description: 'Free synth when done', context: ['EnvelopeBuilder'], insertText: 'cleanup_on_finish()' },
  { name: 'build', signature: '.build() -> NodeRef', description: 'Build the envelope', context: ['EnvelopeBuilder'], insertText: 'build()' },

  // Group methods
  { name: 'remove_effect', signature: '.remove_effect(id: string)', description: 'Remove effect from chain', context: ['GroupHandle'], insertText: 'remove_effect("${1:id}")' },

  // Scheduling

  // Effect

  // Sample
  { name: 'warp_to_bpm', signature: '.warp_to_bpm(bpm: float)', description: 'Time-stretch to BPM', context: ['SampleHandle'], insertText: 'warp_to_bpm(${1:128})' },
  { name: 'slice', signature: '.slice(start_seconds: float, end_seconds: float) -> SampleHandle', description: 'Select a sample time range', context: ['SampleHandle'], insertText: 'slice(${1:0.0}, ${2:1.0})' },

  // Lane

  // Recording
  { name: 'from_group', signature: '.from_group(path: string)', description: 'Set group to record', context: ['RecordHandle'], insertText: 'from_group("${1:main/Group}")' },
  { name: 'bars', signature: '.bars(count: float)', description: 'Set recording length', context: ['RecordHandle'], insertText: 'bars(${1:4})' },
  { name: 'count_in', signature: '.count_in(bars: float)', description: 'Add count-in bars', context: ['RecordHandle'], insertText: 'count_in(${1:1})' },
  { name: 'metronome', signature: '.metronome(enabled: bool)', description: 'Enable metronome', context: ['RecordHandle'], insertText: 'metronome(${1:true})' },
  { name: 'to_file', signature: '.to_file(path: string)', description: 'Save to WAV file', context: ['RecordHandle'], insertText: 'to_file("${1:takes/recording.wav}")' },

  // MelodyGen
];

// Keywords
export const keywords = [
  'let', 'if', 'else', 'for', 'while', 'loop', 'fn', 'return', 'true', 'false',
  'import', 'in', 'continue', 'break', 'throw', 'try', 'catch'
];

// Extract synthdefs from StdlibDocs for autocomplete
export function getSynthdefs() {
  const synthdefs = [];

  for (const category of stdlibCategories) {
    const categoryData = stdlibData[category];
    if (!categoryData?.subcategories) continue;

    for (const [subcategory, items] of Object.entries(categoryData.subcategories)) {
      for (const item of items) {
        if (item.type === 'synthdef' && item.availability !== 'native') {
          synthdefs.push({
            name: item.name,
            description: item.character || item.description,
            category: `${category}/${subcategory}`,
            genre: item.genre,
            params: item.params,
            path: item.path
          });
        }
      }
    }
  }

  return synthdefs;
}

// Extract UGen functions for autocomplete
export function getUGens() {
  const ugens = [];

  for (const [category, items] of Object.entries(ugenData)) {
    for (const ugen of items) {
      // Add both ar and kr versions
      for (const func of ugen.functions || []) {
        if (ugen.pseudo || ugen.unavailable_reason || ugen.requires_plugin || !/_([ak]r|ir)$/.test(func)) continue;
        ugens.push({
          name: func,
          ugenName: ugen.name,
          description: ugen.description,
          category: category,
          inputs: ugen.inputs,
          outputs: ugen.outputs,
          signature: formatUGenSignature(func, ugen.inputs)
        });
      }
    }
  }

  return ugens;
}

function formatUGenSignature(funcName, inputs) {
  if (!inputs || inputs.length === 0) return `${funcName}()`;

  const params = inputs.map(i => {
    const defaultStr = i.default !== undefined ? ` = ${i.default}` : '';
    return `${i.name}${defaultStr}`;
  }).join(', ');

  return `${funcName}(${params})`;
}

// Cached data
let _synthdefs = null;
let _ugens = null;

export function getAllSynthdefs() {
  if (!_synthdefs) _synthdefs = getSynthdefs();
  return _synthdefs;
}

export function getAllUGens() {
  if (!_ugens) _ugens = getUGens();
  return _ugens;
}

// Fuzzy match function
export function fuzzyMatch(text, query) {
  if (!query) return true;
  const lowerText = text.toLowerCase();
  const lowerQuery = query.toLowerCase();

  // Exact prefix match gets highest score
  if (lowerText.startsWith(lowerQuery)) return 100;

  // Contains match
  if (lowerText.includes(lowerQuery)) return 50;

  // Fuzzy match (all chars in order)
  let qi = 0;
  for (let i = 0; i < lowerText.length && qi < lowerQuery.length; i++) {
    if (lowerText[i] === lowerQuery[qi]) qi++;
  }

  return qi === lowerQuery.length ? 25 : 0;
}
