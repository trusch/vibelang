# Granular sampler Tape persistence — pure .vibe pattern

> Tape persistence for the `granular_sampler` synthdef. See the file header in
> `crates/vibelang-std/stdlib/instruments/sampler/granular_sampler.vibe` for
> the as-shipped DSP details.

The Story E "Tape persistence" goal — Tapes that survive hot-reload —
lives entirely at the script tier. There is **no** Rust-side Tape
registry, **no** parallel `Tape` core type, and **no** new buffer
allocator: the existing top-level `allocate_buffer(name, frames,
channels)` Rhai API (commit `7a6eebe`) already gives us a
script-allocated SC buffer whose contents survive synthdef recompiles
as long as the call stays in the script.

The granular_sampler stdlib file ships a thin set of helpers that wrap that
API into a "Tape" abstraction: a Rhai object map that also carries a
segments array and a few attach / fill helpers.

## API surface

All helpers live in `crates/vibelang-std/stdlib/instruments/sampler/granular_sampler.vibe`
— `import` that file to use them.

### `tape(name, frames, channels) -> #{...}`

Allocates a persistent Tape buffer via `allocate_buffer`. Returns an
object map with:

| Key        | Type   | Meaning                                                     |
|------------|--------|-------------------------------------------------------------|
| `name`     | string | Script-side name (also the `allocate_buffer` key).          |
| `bufnum`   | float  | SC bufnum — feed to `voice.set_param("bufnum", r.bufnum)`.  |
| `frames`   | float  | Buffer length in frames.                                    |
| `channels` | int    | 1 or 2.                                                     |
| `segments`  | array  | Segment positions (0..1). Initially empty.                   |

Hot-reload semantics are inherited from `allocate_buffer`: same name +
same `(frames, channels)` ⇒ same SC bufnum ⇒ buffer is not freed and
contents persist.

### `tape_attach(voice, tape) -> voice`

Wires `bufnum` and `num_segments` onto a granular_sampler voice. Returns the
voice for chaining. `num_segments` is `tape.segments.len()` clamped to
≥ 1 — an empty segments array means "single-segment whole-Tape reader".

### `tape_fill_preset(tape, preset) -> voice`

Spawns a one-shot `granular_sampler_tape_fill` voice that writes a generated
waveform into the Tape via `record_buf_ar` with `loop=0` +
`doneAction=2` — the synth frees itself when the buffer is full.
`preset` selects the waveform: 0 = saw, 1 = square, 2 = sine, 3 = pink
noise, ≥4 = silence.

**Re-runs on every script execution that calls it.** To avoid deliberately overwriting overdub
overdubs on each reload, gate the call behind a flag:

```rhai
let bake_default = true;        // first run
// let bake_default = false;     // subsequent runs
if bake_default { tape_fill_preset(r, 0); }
```

## Worked example

See `examples/granular_sampler_tape_persist.vibe` for a full script that
allocates a 10-second Tape, bakes a saw default, sets up 4 evenly-spaced
segments, and sweeps segment select via an LFO.

The minimal pattern is:

```rhai
import "stdlib/instruments/sampler/granular_sampler.vibe";

let r = tape("my_tape", 480000, 1);
r.segments = [0.0, 0.25, 0.5, 0.75];      // metadata; synthdef divides evenly

if false { tape_fill_preset(r, 0); }      // optional one-shot bake

let v = voice("sampler")
    .synth("granular_sampler")
    .set_param("amp", 0.5);
tape_attach(v, r);                        // sets bufnum + num_segments

melody("sampler_hold").on(v).notes("C3").apply();
```

## What's deferred

| Feature                             | Status     | Where it lives                                      |
|-------------------------------------|------------|-----------------------------------------------------|
| Custom (uneven) segment positions    | Deferred   | Needs a synthdef-level read of a positions array.   |
| `.wav` cue-marker → segment import   | Deferred   | Open a follow-up `vibelang-sfz` ticket — the wav loader needs to populate cue markers on `SampleHandle` first. |
| Tape save (`.wav` writer)           | Deferred   | Off-DSP runtime path; not script-tier.              |
| Multi-Tape hot-swap (registry)      | Trivial    | Allocate multiple Tapes with distinct names; pick which one to attach via Rhai conditionals. |
| Tape color cycling (UI parity)      | Out of scope | Display tier, not the synthdef.                  |

## File-backed custom Tapes: unsupported raw-ID path

The native 0.5.0 candidate rejects `SampleHandle.bufnum` and `.buffer_id` during
script evaluation. The former `sample("tape", "loop.wav")` → custom synth
`set_param("bufnum", sample_handle.bufnum)` advice is invalid. Generic sample
playback uses `voice(...).on(sample_handle)`; it does not attach a logical file
buffer to the granular sampler synth. No such custom-param API is exposed.

Use the `tape(...)` / `allocate_buffer(...)` scratch-memory pattern above for
generated or recorded Tapes. Named reservations share the finite session pool
with samples, SFZ and recordings; cleanup retry and held-reader behavior still
require qualification. See [current migrations](../RELEASE_NOTES.md#migrating-from-v040).
