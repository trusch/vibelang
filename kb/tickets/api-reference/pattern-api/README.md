---
title: Pattern API
id: pattern-api
status: open
tags:
- reference
labels:
  area: api
  topic: pattern
created: 2026-03-11T08:36:06.277507179+01:00
updated: 2026-03-11T08:36:06.277507179+01:00
---

# Pattern API

## Functions

- `pattern("name")` → PatternBuilder — create a pattern or clone its last published builder in this evaluation

## PatternBuilder Methods

- `.on(voice)` → self — assign voice to trigger
- `.step("notation")` → self — set step notation string
- `.euclid(hits, steps)` → self — euclidean rhythm
- `.len(beats)` → self — set a beat-valued loop length and scale all step positions
- `.get_length()` / `.length` → float — effective builder length, using the current meter for inferred bars
- `.apply()` → self — publish without changing independent playback intent
- `.start()` / `.launch()` → self — publish and request looping playback; launch aliases start

Content setters edit the returned value. Publication stores the complete builder
for same-evaluation lookup, including after `.start()`. Copies are snapshots:
publishing an older copy replaces newer named content. Lookup resets each
evaluation and does not read live runtime state.

Without `.len()`, each nonempty `|`-separated part fills one current-meter bar
at length-read/publication time: `numerator * 4 / denominator` quarter-note
beats (3 in 3/4 or 6/8; 4 in 4/4). Spaces only aid readability. Explicit
`.len()` scales the whole pattern regardless of setter order. A signature
change alone leaves published configs intact; republishing reevaluates bar intent.

[`Sequence.clip()`](../sequence-api/README.md#clip-content-publication) publishes
the supplied Pattern builder before appending its clip, so inline content needs
no separate `.apply()`. This preserves independent playback intent and stores
the complete builder for named lookup within the current evaluation.

## Euclidean Rhythms

```rhai
pattern("clave").on(perc).euclid(5, 16).start();
// Distributes 5 hits evenly across 16 steps
```
