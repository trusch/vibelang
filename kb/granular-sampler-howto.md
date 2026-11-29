# Granular sampler — How-To

User manual for the `granular_sampler` synthdef family in `vibelang-std`.

The implementation is a practical Eurorack-style tape-and-microsound sampler;
approximation boundaries are documented directly here.

## Mental Model

The granular sampler is a tape-and-microsound instrument. It arranges sound as:

* **Tape** — the active stereo buffer.
* **Segment** — a region inside the Tape.
* **Grain** — a grain inside the active Segment.

The VibeLang `granular_sampler` synthdef implements a practical playback/recording
core: multi-segment selection, Speed, overdub recording,
grain size/grain overlap granular playback, clocked grain shift/Time Stretch behavior,
and a named end gate CV output.

## Outputs

| Port | Rate | Meaning |
|---|---|---|
| `left` | ar | Left audio output. |
| `right` | ar | Right audio output. |
| `end_gate` | kr | 10 V-style End-of-Segment/Grain pulse. |

## Inputs

| Input | Width | Meaning |
|---|---:|---|
| `overdub` | 1 | Mono overdub recording source. Unpatched inputs are silent. |

With no explicit routes, VibeLang routes the first two audio ports to the
voice group and leaves the `end_gate` CV port muted. Route `end_gate` to a param when
you need patch-style control:

```vibe
let m = voice("sampler").synth("granular_sampler");
let target = voice("target").synth("some_voice");
m.output("end_gate").to_param(target, "gate");
```

## Parameters

| Param | Default | Meaning |
|---|---:|---|
| `bufnum` | 0.0 | Active Tape buffer. Use `tape(...).bufnum` (scratch memory); file SampleHandle raw IDs reject. |
| `num_segments` | 1.0 | Number of evenly divided Segments in the Tape. |
| `segment_select` | 0.0 | Selects the pending Segment. Audible changes commit at end-of-segment. |
| `overdub` | 0.0 | overdub amount. Values above `0.001` also enable recording. |
| `clock` | 0.0 | Control-rate clock input for grain shift / Time Stretch. |
| `speed` | 0.0 | Bipolar speed/direction. `+1` is +12 ST, `-1` is about -26 ST. |
| `scan` | 0.0 | Start offset inside the active Segment. |
| `grain_size` | 0.0 | Grain duration. `0` uses whole-segment playback. |
| `grain_overlap` | 0.0 | Grain overlap, stereo pan spread, pitch scatter, and clock-mode selector. |
| `amp` | 0.5 | Audio output gain. |
| `play_gate` | 1.0 | Click-smoothed audible gate; synth instance stays alive. |
| `gate` | 1.0 | ASR lifecycle gate. |

## Loading A Tape

File-backed custom-buffer playback through `sample(...).bufnum` is unsupported
in the native 0.5.0 candidate: the raw SampleHandle getter now raises an error
instead of exposing placeholder zero. `voice.on(sample_handle)` is supported
for generic file-sample playback, but selects the generic sample synth and is
not a way to attach that file buffer to granular sampler. There is no public logical
file-buffer custom-param attachment API. Use generated or recorded scratch
Tapes below for granular sampler; candidate buffer cleanup/audio remains unqualified.

For recorded or generated scratch Tapes, use the helper wrapper around
`allocate_buffer`. Named reservations persist within the session; ownership
cleanup and audio verification remain required:

```vibe
import "stdlib/instruments/sampler/granular_sampler.vibe";
let r = tape("blank_tape", 480000, 2);  // 10 seconds at 48 kHz

let v = voice("sampler")
    .synth("granular_sampler")
    .set_param("overdub", 0.4);

tape_attach(v, r);
v.input("overdub").from(source_voice);
```

`tape_fill_preset(tape, preset)` can seed a Tape with a generated waveform:

| Preset | Source |
|---:|---|
| `0` | Saw |
| `1` | Square |
| `2` | Sine |
| `3` | Pink noise |
| `4+` | Silence |

Guard preset fills during normal work; they rerun on every script reload.

## Speed

The synthdef uses the Eurorack-style asymmetric range:

| `speed` | Playback behavior |
|---:|---|
| `+1.0` | Forward, about +12 ST. |
| `+0.7937` | Unity forward playback. |
| `0.0` | Halt. |
| `-1.0` | Reverse, about -26 ST. |

The mapping is cubic around center so slow warble and near-halt gestures have
usable resolution.

## Segments And Grains

`num_segments` divides the Tape into equal regions. `segment_select` selects the
pending region, but playback switches at end-of-segment so segment changes do not click in
the middle of a Segment.

`grain_size` crossfades from whole-segment playback into `grain_buf_ar` granular
playback. `grain_overlap` follows a practical staircase:

* low values leave gaps between Grains,
* mid values increase overlap and add stereo pan scatter,
* high values add per-grain pitch scatter.

Clocked behavior follows the hardware control idea:

* with `clock` patched, `grain_size > 0.02`, and `grain_overlap < 0.46`, the clock advances
  grain shift positions,
* with `clock` patched, `grain_size > 0.02`, and `grain_overlap >= 0.46`, the clock drives
  Time Stretch positions while Speed behaves more like pitch.

## overdub

`overdub > 0.001` enables the internal recorder. The recorder writes forward at
unit rate with `recLevel = 1 - overdub` and `preLevel = overdub`, which gives practical
overdub/decay behavior. The recorder reads the mono `overdub` named input; legacy
scripts that relied on implicit hardware input 0 must patch a source explicitly.
A true separate hardware REC gate is not exposed yet.

## Approximation Caveats

* Segments are evenly divided. `.wav` cue chunks and arbitrary marker positions
  are not imported yet.
* Whole-segment playback reads the first Tape channel and duplicates it; the
  granular branch uses true stereo `grain_buf_ar`.
* Clock-rate validation is not enforced in DSP. Very slow clocks stutter; very
  fast clocks can overrun reads.
* overdub recording is inferred from `overdub > 0.001`; hardware-style REC-with-overdub-at-0
  overwrite behavior needs a future explicit record gate.
* Tape persistence is script-level via `allocate_buffer`, not SD-card `.wav`
  persistence.

## Examples

* `examples/granular_sampler_loop.vibe`
* `examples/granular_sampler_segments.vibe`
* `examples/granular_sampler_granular.vibe`
* `examples/granular_sampler_grain_shift.vibe`
* `examples/granular_sampler_time_stretch.vibe`
* `examples/granular_sampler_tape_persist.vibe`
