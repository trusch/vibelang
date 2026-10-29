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
- `.clip(range, element)` → self — publish and place a Pattern, Melody, Fade, or nested Sequence; invalid arguments raise a script error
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
0.5..2.75             // fractional beat endpoints are preserved
```

Use a numeric half-open range (`start..end`) with finite endpoints and
`0 <= start < end`. Inclusive ranges, arrays, strings, empty/reversed ranges,
and unsupported operands raise checked script errors. Endpoints must be below
140737488355328 beats (the runtime Beat representation limit). Timing uses
1/65536-beat fixed-point precision; a range that collapses to an empty interval
at that precision is rejected. The final sequence still needs a loop length
that contains its Pattern/Melody clips.

Integral endpoints, including `0..bars(8)` and `0.0..4.0`, retain integer
range behavior for iteration and membership elsewhere in the language.
Fractional ranges carry floating-point endpoints for clips; they are not
integer iterators. Nonfinite range endpoints raise a checked error.

## Clip content publication

`.clip()` publishes the supplied Pattern, Melody, or nested Sequence builder
as if `.apply()` were called, then appends the clip. Inline content needs no
separate `.apply()`:

```rhai
import "stdlib/synths/tb303.vibe";
let v = voice("lead").synth("tb303_bass");
sequence("s").loop_beats(8.0)
    .clip(0.5..4.5, pattern("pulse").on(v).step("x..."))
    .clip(0.5..4.5, melody("line").on(v).notes("C4 D4"))
    .start();
```

Anonymous Pattern/Melody operands resolve their names before publication.
Previously applied or started builders remain valid operands. Publishing a
clip operand preserves its independent playback intent; it does not start it
independently. The enclosing sequence is published by its own `.apply()` or
`.start()`. Range validation and Pattern parsing finish before appending the
clip; a rejected call leaves the existing sequence builder and published
content intact. Argument expressions may publish their own changes before
`.clip()` runs; this is not whole-script rollback.

Clips refer to names/IDs within the current evaluation. Repeating the same
operand adds another clip. Publishing another value with the same name,
including an older retained builder, replaces that name's complete snapshot
for all its clips. Empty Pattern/Melody content is allowed and produces no
notes. This is the current value-builder model; copies do not track later
edits automatically.

Pattern/Melody ranges control their active interval. Fade and nested Sequence
clips use the range start as their launch time; Fade `.over()` and the nested
Sequence's loop length determine their own duration. Their range end does not
trim that duration. All clip kinds require a valid range.

## Example

```rhai
sequence("arrangement")
    .loop_bars(32)
    .clip(0..bars(8), intro_hat)
    .clip(bars(8)..bars(16), kick_basic)
    .clip(bars(16)..bars(32), full_drums)
    .start();
```
