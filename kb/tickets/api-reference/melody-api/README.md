---
title: Melody API
id: melody-api
status: open
tags:
- reference
labels:
  area: api
  topic: melody
created: 2026-03-11T08:36:06.337998632+01:00
updated: 2026-03-11T08:36:06.337998632+01:00
---

# Melody API

## Functions

- `melody("name")` → MelodyBuilder — create a melody or clone its last published builder in this evaluation

## MelodyBuilder Methods

- `.on(voice)` → self — assign voice
- `.notes("notation")` → self — add notes from a notation string
- `.gate_ratio(ratio)` → self — set a finite `0 < ratio <= 1` for all relative note spans at publication
- `.transpose(semitones)` → self — set transposition
- `.apply()` → self — publish the builder without starting playback
- `.start()` → self — publish and start immediately (loop)
- `.launch()` → self — alias of `.start()`

## Named lookup and edits

Setters edit the returned value builder. `.apply()`, `.start()` and `.launch()`
publish the complete builder for later same-name lookup, retaining the voice,
notes and authored settings. For example:

```rhai
import "stdlib/synths/acid_mono.vibe";
let v = voice("lead").synth("acid_envelope_bass");
melody("m").on(v).notes("C4 D4").start();
melody("m").transpose(12).start(); // same voice, C5 and D5
```

Keep the returned value when preparing an edit: `let edit = melody("m").transpose(7);`
does not publish until `edit.apply()`, `edit.start()`, or passing `edit` to
[`Sequence.clip()`](../sequence-api/README.md#clip-content-publication).
Lookup returns a snapshot;
retained handles do not merge later edits. Publishing an older handle replaces
the named builder with that handle's complete value. `.apply()` preserves the
current playback intent; `.stop()` changes that intent without discarding content.
Registries reset for each script evaluation, including after an error. Lookup
does not retrieve previous-evaluation or live runtime state.

## Notes and meter

`.notes("C4 D4 | E4 -")` parses pitches when called; put `.root()` / `.scale()`
before `.notes()` for scale-degree notation. Each nonempty `|`-separated part
fills a bar. Its implicit positions and durations scale to the current meter
when published: one bar is `numerator * 4 / denominator` quarter-note beats.
Changing root/scale afterward does not reparse pitches.

`.len(beats)` sets the loop length without rescaling string-note bars. Explicit
`.add_note(beat, midi, velocity, duration)` and `.add_chord(beat, midi_array,
velocity, duration)` use beat-valued positions/durations. String `[gate=0.25]`
overrides duration with 0.25 beats, independently of meter. Numeric MIDI arrays
are also accepted by `.notes()`; arrays of note-name strings are unsupported.
Array notes use the loop grid at their call site, retaining bar intent when
the loop is implicit, or beat intent when `.len()` is already explicit.
For arrays, set `.gate(ratio)` before `.notes(array)` to choose the duration
ratio. String notation uses token/tie durations and its explicit `[gate=beats]`
overrides; `.gate(ratio)` does not change those string-note durations.

Changing the signature alone leaves published configs intact; republishing
reevaluates retained bar intent. See the complete
[meter recipe](../sequence-api/README.md#meter-and-publication-recipe).


## Explicit gate ratio

`.gate_ratio(r)` applies the latest ratio to every relative note in the builder,
including earlier and later `.notes()` batches. It works before or after
`.notes()` for strings, numeric arrays, bracket/suffix chords, and scale degrees.
Each note keeps its original grid and ungated span. A tied note uses the full
span through its ties, including across bars, with one onset. For example,
`"C4 - - ."` in 4/4 spans three beats; ratio 0.25 makes its duration 0.75 beats.
`"C4 - | - ."` spans six beats; the same ratio gives 1.5 beats.

Repeated setters replace the ratio. Repeated `.apply()`, `.start()`, `.launch()`
and `Sequence.clip()` recompute from raw spans without compounding. Legacy
`.gate()` never overrides explicit ratio mode. Without `.gate_ratio()`, defaults
remain full token/tie spans for strings and a captured 0.5 ratio for arrays;
the legacy `.gate()` behavior described above is unchanged.

Per-note `[gate=beats]` takes precedence over the ratio, ties and meter. It is an
absolute beat duration and may exceed 1 or the token span: `[gate=2.5]` means
2.5 beats. `.add_note()` / `.add_chord()` durations also remain absolute beats.
The ratio does not change onset positions, loop length, pitch parsing, or the
existing `.len()` call-order rules.

Named publication retains the ratio and raw spans. Same-name lookup clones the
last successful publication, and a retained older builder can replace it with
its own ratio or legacy settings. Setter-only edits remain unpublished, and
registries reset on each evaluation.

The setter rejects zero, negatives, values greater than 1, NaN and infinity,
with an error identifying `melody.gate_ratio()` and the value/range. Publication
in ratio mode also rejects invalid effective durations before conversion:
durations must be finite, positive, fit `Beat`, and reach at least one tick
(1/65536 beat). A valid small scalar can therefore fail at publication. The same
checks cover absolute overrides and explicit-note durations; staged configs
also use the existing length, position, velocity and swing validation rules.
Unknown/malformed notation parameters retain the existing lenient grammar.

Failed opted-in publication leaves melody names/IDs, the last published builder,
authored config and playback intent intact; a failed `Sequence.clip()` adds no
clip. This is local to that operation: earlier successful script writes and
voice synchronization from `.on(Voice)` survive. Successful Rhai calls still
return their builders. Rust callers of `Melody::apply`, `start`, `launch` and
`sync_to_state` must now handle `Result`.

## Explicit gate ratio recipe

This separate whole script uses the new operation, both setter orders, a tied
span, an absolute beat override, and a named update. The string default and
explicit-note controls keep their original beat durations.

```rhai
import "stdlib/synths/acid_mono.vibe";
set_tempo(120);
set_time_signature(4, 4);
let v = voice("ratio_lead").synth("acid_envelope_bass");
let tied = melody("ratio_tied").on(v).notes("C4 - - .")
    .gate_ratio(0.25).apply(); // 0.75 beats, one onset
let beats = melody("ratio_beats").on(v).gate_ratio(0.2)
    .notes("[C4 E4][gate=2.5] - . .").apply(); // 2.5 beats per chord note
melody("ratio_array").on(v).gate_ratio(0.25)
    .notes([60, 62, 64, 65]).apply();
melody("ratio_array").gate_ratio(0.75).apply(); // each duration now 0.75 beats
let defaults = melody("ratio_default").on(v).notes("G4 - . .").apply(); // 2 beats
let absolute = melody("ratio_absolute").on(v).gate_ratio(0.1)
    .add_note(0.25, 72, 0.8, 0.5)
    .add_chord(1.0, [64, 67], 0.8, 0.75).apply();
sequence("gate_ratio_recipe").loop_beats(16.0)
    .clip(0..4, tied).clip(4..8, beats)
    .clip(8..12, melody("ratio_array"))
    .clip(12..16, defaults).clip(12..16, absolute).start();
```
