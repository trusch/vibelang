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
import "stdlib/synths/acid_mono.vibe";
let v = voice("lead").synth("acid_envelope_bass");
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
import "stdlib/synths/acid_mono.vibe";
let v = voice("lead").synth("acid_envelope_bass");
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

Pattern/Melody ranges control their active interval; activation keeps content
on its global beat grid rather than shifting notes by the clip start. For
example, a half-bar hit activated at beat 0.25 still occurs at global beat 1.5
in 3/4 or 6/8, and beat 2.0 in 4/4. Fade and nested Sequence clips use the range
start as their launch time; Fade `.over()` and the nested Sequence's loop
length determine their own duration. Their range end does not trim that
duration. All clip kinds require a valid range.

Sequences started by scripts loop by default. At the loop boundary a full-span
Pattern/Melody remains active on its global grid, and Fade clips can trigger
again when their start is crossed. Tutorial 13's 32-beat arrangement therefore
continues with A3 and restarts its opening 16-beat filter fade at beat 32.

## Meter and publication recipe

Complete script; source-derived expectations below are **UNRUN**:

```rhai
import "stdlib/drums/kicks/kick_808.vibe";
import "stdlib/leads/synth/lead_saw.vibe";
set_tempo(120);
set_time_signature(4, 4);
let kick = voice("kick").synth("kick_808").gain(db(-12));
let lead = voice("lead").synth("lead_saw").gain(db(-18));
let pulse = pattern("pulse").on(kick).step("xx");
let line = melody("line").on(lead).notes("C4 D4[gate=0.25]");
let swell = fade("swell").on_voice(lead).param("amp")
    .from(db(-18)).to(db(-12)).over_bars(1);
let child = sequence("child").loop_bars(1);
let song = sequence("song").loop_bars(2).clip(0..3, swell);

set_time_signature(6, 8);
child = child.clip(0..bars(1), line); // publishes line now, without starting it
song = song.clip(0.5..bars(2), pulse).clip(0..bars(1), child);
song.start(); // publishes song and resolves its Fade duration now
sequence("song").start(); // complete named lookup retains all three clips
```

Expected authored state: `pulse` length 3, hit positions 0 and 1.5; `line`
length 3, MIDI 60/62 at 0/1.5 with durations 1.5/0.25; `child` length 3;
`song` length 6 with Fade at 0 (duration 3), Pattern interval 0.5..6, child
Sequence at 0. Only `song` has independent sequence playback intent; the
Pattern/Melody/child are published by their clip calls. Runtime verification
must observe the child melody's notes/target, kick triggers while its clip is
active, and the amp fade reaching its target after 3 beats. Authored configs
alone do not establish scheduling or audible output.

Pattern getters/publication, Melody/Sequence publication, and standalone
Fade `.start()` or containing Sequence publication resolve current meter.
Numeric endpoints (including `bars(n)`) are already evaluated at their call
sites. Here the Fade is clipped before the signature change but resolves its
one-bar duration when `song.start()` publishes it. Changing the signature
alone does not rewrite existing configs. Republishing a builder reevaluates
its bar intent, but retains previously computed numeric clip endpoints and
does not automatically republish its named Pattern/Melody/child dependencies.
Keep those intervals consistent when changing meter.

These contracts are implemented by `api/sequence.rs` (`clip_*`,
`validate_clip_range`, `sync_to_state`, `Fade::to_config`), `api/pattern.rs`
(`effective_length`, `sync_to_state`), `api/melody.rs` (`notes`, `sync_to_state`)
and `api/helpers.rs` (range helpers) under `crates/vibelang-rhai/src`.
Runtime clip activation is in `crates/vibelang-core/src/handlers/sequences.rs`.
