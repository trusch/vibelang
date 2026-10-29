---
title: Sequence API
id: sequence-api
status: open
tags:
- reference
labels:
  area: api
  topic: sequence
created: 2026-03-11T08:36:06.464981387+01:00
updated: 2026-03-11T08:36:06.464981387+01:00
---

# Sequence API

## Functions

- `sequence("name")` → SequenceBuilder — create a sequence or clone its last published builder in this evaluation

## SequenceBuilder Methods

- `.loop_bars(n)` → self — total length in bars (loop point)
- `.loop_beats(n)` → self — total length in beats
- `.clip(range, element)` → self — place pattern/melody/fade in time range
- `.apply()` → self — publish the builder without starting playback
- `.start()` → unit — publish and start the sequence
- `.launch()` → unit — deprecated alias of `.start()`

## Named lookup and edits

Setters edit the returned value builder. `.apply()`, `.start()` and `.launch()`
publish the complete sequence for later same-name lookup, retaining clips and
the authored loop length:

```rhai
import "stdlib/synths/tb303.vibe";
let v = voice("lead").synth("tb303_bass");
let m = melody("line").on(v).notes("C4 D4").apply();
sequence("s").loop_beats(8.0).clip(0..4, m).start();
sequence("s").loop_beats(16.0).start(); // retains the melody clip
sequence("s").start();                 // retains the 16-beat loop
```

`.apply()` returns the builder, while `.start()` and `.launch()` return unit.
Keep a builder handle before starting if it is needed later. Unpublished edits
do not change named lookup. Lookup returns a snapshot; retained handles do not
merge later edits. Publishing an older handle replaces the named sequence with
that handle's complete value. `.apply()` preserves current playback intent;
`.stop()` changes that intent without discarding clips or loop settings.
Registries reset for each script evaluation, including after an error. Lookup
does not retrieve previous-evaluation or live runtime state.

## Range Syntax

```rhai
0..bars(8)             // bar 0 to 8
bars(8)..bars(16)      // bar 8 to 16
```

## Example

```rhai
sequence("arrangement")
    .loop_bars(32)
    .clip(0..bars(8), intro_hat)
    .clip(bars(8)..bars(16), kick_basic)
    .clip(bars(16)..bars(32), full_drums)
    .start();
```
