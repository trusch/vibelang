---
title: SFZ Instrument
id: sfz-instrument
status: open
tags:
- concept
labels:
  area: core
  topic: sfz
created: 2026-03-11T08:35:45.494144695+01:00
updated: 2026-03-11T08:35:45.494144695+01:00
---

# SFZ Instrument

VibeLang supports **SFZ instruments** — sample-based sounds using the open SFZ format.

## Creation

```rhai
let instrument = load_sfz("piano", "path/to/piano.sfz");
let piano = voice("piano").on(instrument).gain(db(-6));
melody("piano_line").on(piano).notes("C4 - E4 - | G4 - - .").start();
```

## How It Works

1. SFZ file defines regions (note-to-sample mappings)
2. On note trigger, the matching sample is selected
3. Playback rate is calculated from `pitch_keycenter`

## Known Issues

**pitch_keycenter**: Set it to the recorded sample's MIDI pitch for predictable
repitching. Missing values use parser defaults, not an inferred recording pitch.

Melodies schedule note-offs and SFZ playback releases through the gate.
Voice `note_on`/`note_off` are unregistered; there is no manual Voice workaround.
Current sustain/loop audio and cleanup failure paths remain unqualified.

SFZ selects the first matching region; layering is unsupported. Invalidation
compares only the declared path: same-path `.sfz`, include and referenced WAV
edits are not detected. Watchers filter to `.vibe`; saving the script does not
invalidate those assets. Change the declared path/name or restart after edits.
This limitation is broader than WAV-only invalidation and is not repaired here.

## Playback Rate

```
rate = midi_to_freq(target_note) / midi_to_freq(pitch_keycenter)
```
