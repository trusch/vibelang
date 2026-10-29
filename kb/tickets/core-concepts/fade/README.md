---
title: Fade
id: fade
status: open
tags:
- concept
labels:
  area: core
  topic: fade
created: 2026-03-11T08:35:45.315130507+01:00
updated: 2026-03-11T08:35:45.315130507+01:00
---

# Fade

A **fade** automates a parameter over time — filter sweeps, volume ramps, effect transitions.

## Creation

```rhai
let filter_sweep = fade("filter_sweep")
    .on_voice("bass")
    .param("cutoff")
    .from(400.0)
    .to(4000.0)
    .over_bars(8)
    .apply();
```

## Targets

- `.on_voice("name")` — automate a voice parameter
- `.on_group("name")` — automate a group parameter
- `.on_effect("name")` — automate an effect parameter

## Methods

- `fade("name")` — create
- `.param("key")` — which parameter to automate
- `.from(value)` — start value
- `.to(value)` — end value
- `.over_bars(n)` — duration in bars
- `.apply()` — return the builder without publishing or starting it
- `.start()` — publish and request a standalone fade

`.over_bars(n)` takes an integer and resolves current meter at standalone
start or containing Sequence publication: one bar is 3 quarter-note beats in
3/4 or 6/8, and 4 in 4/4. `.over(beats)` sets an explicit beat duration.

## Usage in Sequences

Place fades in sequence clips to synchronize with other elements:

The `.apply()` above is optional for this use; the containing sequence
publishes the fade config. Its range start positions the fade, and
`.over_bars()` determines its duration (the range end does not trim it).

```rhai
sequence("seq")
    .loop_bars(8)
    .clip(0..bars(8), bass_melody)
    .clip(0..bars(8), filter_sweep)  // fade plays alongside melody
    .start();
```
