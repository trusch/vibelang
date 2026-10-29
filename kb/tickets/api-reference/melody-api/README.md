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
- `.notes("notation")` → self — set note notation string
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
