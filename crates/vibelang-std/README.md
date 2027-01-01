# vibelang-std

Standard library of VibeLang sound design files.

## Overview

`vibelang-std` provides a comprehensive collection of ready-to-use `.vibe` instrument and effect files. The library is embedded in the binary at compile time and automatically extracted to the user's data directory on first run.

## Sound Library

**580+ sounds** organized by category:

| Category | Count | Description |
|----------|-------|-------------|
| **drums/** | 125 | Kicks, snares, hihats, toms, cymbals, percussion, claps, drum machines, breakbeats, foley, latin |
| **bass/** | 75 | Sub bass, acid, reese, resonant analog, acoustic, pluck, genre-specific |
| **leads/** | 50 | Classic synth leads, modern leads, organic leads, pluck variations |
| **pads/** | 41 | Analog pads, cinematic, textural, movement-based |
| **keys/** | 19 | Grand piano, tine and reed electric pianos, harpsichord, tape keys, drawbar organ |
| **synths/** | 16 | Classic synths including triple-oscillator monos, chorused polys, and resonant acid basses |
| **world/** | 24 | Sitar, tabla, kalimba, koto, oud, erhu, didgeridoo, handpan |
| **orchestral/** | 28 | Strings, brass, woodwinds, timpani, bells |
| **strings/** | 4 | Acoustic guitar, electric guitar, bass, string ensemble |
| **brass/** | 1 | Brass section |
| **woodwinds/** | 1 | Oboe |
| **vocals/** | 8 | Vocal pads and formants |
| **fx/** | 20 | Risers, downers, sweeps, transitions, impacts |
| **cinematic/** | 4 | Braam, impact, drone, whoosh |
| **effects/** | 66 | Delays, reverbs, filters, modulation, dynamics, distortion, spatial |
| **utility/** | 6 | Noise generators, click track, tuner, silence |
| **theory/** | - | Scales, chords, progressions helpers |
| **theory/melodies/** | - | [Score-backed classical, folk and ragtime excerpts](stdlib/theory/melodies/CATALOG.md) |

## Spectral resynth rack catalogue

The Eurorack-style stdlib modules are documented in the
stdlib catalogue:

- [`stdlib/README.md`](stdlib/README.md#spectral-resynth-rack-catalogue)
  lists import paths, parameters, named inputs, named outputs, and caveats for
  the spectral analyzer oscillator, granular sampler, dual function generator, chaos random generator, phase-locked clock, cartesian sequencer, pressure pads, CV router,
  crossfade pan mixer, stereo peak filter, dual low-pass gate, and color delay.
- [`../../kb/spectral-resynth-rack-implementation-status.md`](../../kb/spectral-resynth-rack-implementation-status.md)
  records the concise implementation status.

## Directory Structure

```
stdlib/
├── index.vibe           # Main import (loads all)
├── drums/
│   ├── index.vibe
│   ├── kicks/
│   ├── snares/
│   ├── hihats/
│   └── ...
├── bass/
│   ├── index.vibe
│   ├── acoustic/
│   ├── synth/
│   └── ...
├── leads/
├── pads/
├── keys/
├── synths/
├── effects/
│   ├── index.vibe
│   ├── delays/
│   ├── reverbs/
│   ├── filters/
│   └── ...
├── fx/
│   ├── risers/
│   ├── downers/
│   ├── sweeps/
│   └── transitions/
└── ...
```

## Processor Authoring

Patchable audio processors live under
`stdlib/processors/<category>/<name>.vibe`. They are regular
`define_synthdef(...)` files that declare audio-rate named inputs with
`.input(name)` or `.input(name, channels)` and expose their primary source
output as `out`.

Authoring conventions:

- Use `body_map(|p| { ... })` whenever inputs are declared, and read inputs as
  `p.inputs.<name>`.
- Use primary input `in` for single-input passthroughs, filters, and similar
  inline processors where parent-group autofeed is useful.
- Use role names such as `carrier`, `modulator`, `sidechain`, `a`, or `b` for
  multi-input processors so unpatched jacks stay explicit and silent.
- Keep the primary output named `out`, because
  `target.input("name").from(source_voice)` reads the source voice's default
  output port `out`.
- Follow the approved catalogue in
  `design-named-input-stdlib-primitive-catalogue` for first-batch processor
  paths, widths, jack names, and parameter names.

## Usage

```rhai
// Import specific sounds
import "stdlib/drums/kicks/kick_808.vibe";
import "stdlib/bass/sub/sub_deep.vibe";

// Or import entire categories
import "stdlib/drums/index.vibe";

// Use the synths
let kick = voice("kick").synth("kick_808").gain(db(-6));
```

## Installation Path

The stdlib is automatically extracted to:

- **Linux**: `${XDG_DATA_HOME:-$HOME/.local/share}/vibelang/stdlib/`
- **macOS**: `~/Library/Application Support/vibelang/stdlib/`
- **Windows**: `C:\Users\<User>\AppData\Roaming\vibelang\stdlib\`

## API

```rust
use vibelang_std::{stdlib_path, embedded_stdlib};

// Get the stdlib path (extracts if needed)
let path = stdlib_path();

// Access embedded files directly
let dir = embedded_stdlib();
```

## Version Management

The stdlib is extracted when its index or version marker is missing, or the
package version changes. A stale extraction revision within the same package
version triggers a fresh extraction and preserves the prior directory in a
numbered sibling backup. A matching version and revision with an existing
index keeps the cache as-is.

An upgrade to the 0.5.1 score-backed catalogue clears the previous bundled
melody files before installing the fresh excerpts. See the [catalogue](stdlib/theory/melodies/CATALOG.md)
for the callable names, sources and loop lengths.

## Customization

All sounds are plain `.vibe` files - you can:
- Copy them to your project and modify
- Use them as templates for your own sounds
- Read them to learn synthesis techniques

Example sound file (`kick_808.vibe`):
```rhai
define_synthdef("kick_808")
    .param("freq", 55.0)
    .param("amp", 0.8)
    .param("gate", 1.0)
    .body(|freq, amp, gate| {
        let pitch_env = env_perc(0.001, 0.15);
        let pitch_eg = env_gen(pitch_env, gate, 0.0);
        let osc_freq = freq + (freq * 4.0 * pitch_eg);

        let osc = sin_osc_ar(osc_freq);

        let amp_env = env_perc(0.001, 0.4);
        let amp_eg = env_gen(amp_env, gate, 2.0);

        osc * amp_eg * amp
    });
```

## Dependencies

- **include_dir** - Compile-time file embedding
- **dirs** - Cross-platform directory paths

## License

MIT OR Apache-2.0
