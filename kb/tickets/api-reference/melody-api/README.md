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
- `.transpose(semitones)` → self — set transposition
- `.apply()` → self — publish the builder without starting playback
- `.start()` → self — publish and start immediately (loop)
- `.launch()` → self — alias of `.start()`

## Named lookup and edits

Setters edit the returned value builder. `.apply()`, `.start()` and `.launch()`
publish the complete builder for later same-name lookup, retaining the voice,
notes and authored settings. For example:

```rhai
import "stdlib/synths/tb303.vibe";
let v = voice("lead").synth("tb303_bass");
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
