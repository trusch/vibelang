---
title: Sequence
id: sequence
status: open
tags:
- concept
labels:
  area: core
  topic: sequence
created: 2026-03-11T08:35:45.257870158+01:00
updated: 2026-03-11T08:35:45.257870158+01:00
---

# Sequence

A **sequence** arranges patterns, melodies, and fades over time — like the arrangement view in a DAW. Enables song structures with intro, drop, breakdown, etc.

## Creation

```rhai
sequence("drums_seq")
    .loop_bars(32)
    .clip(0..bars(8), hihat_basic)
    .clip(bars(8)..bars(16), kick_basic)
    .clip(bars(16)..bars(24), kick_busy)
    .clip(bars(16)..bars(24), snare_basic)
    .start();
```

## Methods

- `sequence("name")` — create with unique name
- `.loop_bars(n)` — set total length in bars (loop point)
- `.clip(range, element)` — validate and place Pattern, Melody, Fade or child Sequence content
- `.apply()` — publish the Sequence and return its builder, preserving playback intent
- `.start()` — publish/start the Sequence; returns unit `()`

Pattern/Melody/child Sequence values publish at the clip call. Fade configs
publish with their containing Sequence.

## Time Ranges

Use `bars()` helper with range operator `..`:

```rhai
0..bars(8)            // bar 0 to 8
bars(8)..bars(16)     // bar 8 to 16
```

Endpoints are quarter-note beats; fractional values are preserved to
1/65536-beat precision. `bars(n)` evaluates immediately in the current meter
(`numerator * 4 / denominator` beats/bar). `.loop_bars()` resolves meter at
Sequence publication. Unsupported operands/ranges raise checked script errors.

## Playback intent

- Pattern/melody with `.start()` → plays immediately, loops forever
- Pattern/melody supplied to `.clip()` → published without separate `.apply()` or `.start()`
- Clip publication preserves existing independent playback intent; avoid starting clip content independently when the sequence should control it

Named lookup after apply/start retains all clips and loop intent within this
evaluation. It returns a value snapshot, so publishing an older retained builder
can overwrite newer named state. See the complete
[meter recipe and clip contract](../../api-reference/sequence-api/README.md).
