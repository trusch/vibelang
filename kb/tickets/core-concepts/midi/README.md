---
title: MIDI
id: midi
status: open
tags:
- concept
labels:
  area: core
  topic: midi
created: 2026-03-11T08:35:45.557258289+01:00
updated: 2026-03-11T08:35:45.557258289+01:00
---

# MIDI

VibeLang supports **MIDI input** and **MIDI output** (experimental).

## MIDI Input

```rhai
import "stdlib/synths/acid_mono.vibe";
let lead = voice("lead").synth("acid_envelope_bass");
midi_device("Keyboard").keys().channel(1).to(lead);
let synth = midi_device("Synth").channel(1);
voice("hardware").on(synth);
synth.program_change(1, 42);
```

MIDI requires the `midi` Cargo feature, enabled in the default CLI. Device
selection depends on real connected endpoints; unavailable/ambiguous named
outputs reject instead of reusing input enumeration indices. Candidate device
and audio execution remains unqualified.

Direct device channels are 1..16, program/note/CC values 0..127. Legacy
`Voice.channel` and channel getters remain zero-based 0..15; prefer the device
setter before `.on(device)`. `MidiDevice.note_on/note_off` send MIDI; those
methods are not available on audio Voices.

High-resolution direct methods use actual connected transport capabilities.
Stock midir outputs MIDI1 bytes with defined downscaling, not native UMP.
Per-note messages without an equivalent, nonzero UMP groups and unsupported
note attributes reject before batch writes. Full-resolution UMP requires an
installed UMP output transport; the shipped midir driver has none. Partial
write failures do not roll back earlier output. Input UMP support does not
establish direct high-resolution hardware qualification. See the current
[MIDI API notes](../../../../crates/vibelang-rhai/src/api/midi/README.md).
