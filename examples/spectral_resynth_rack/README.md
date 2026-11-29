# Spectral Resynth Rack Patch

This example is a modular rack patch built from the VibeLang stdlib modules.

## Run

Build the CLI first if needed, then run the patch from this example directory:

```bash
bash -c "cd examples/spectral_resynth_rack && ../../target/release/vibe main.vibe"
```

For a source-tree smoke run without watch mode:

```bash
bash -c "cargo run -q -p vibelang-cli -- run --no-watch --no-api --no-jack-connect -I crates/vibelang-std examples/spectral_resynth_rack/main.vibe"
```

## Smoke Verification

Build the release CLI, then run the bounded host smoke harness from the project
root:

```bash
cargo build --release -p vibelang-cli
bash examples/spectral_resynth_rack/smoke.sh
```

The harness runs the release CLI against scsynth in deterministic no-watch mode:

```bash
RUST_LOG=info ./target/release/vibe run --no-watch --no-api --no-jack-connect examples/spectral_resynth_rack/main.vibe
```

It runs with a temporary `XDG_DATA_HOME` so the release binary extracts the
current embedded stdlib instead of reusing a stale user-local stdlib cache. It
sends `SIGINT` after 20 seconds by default
(`VIBE_RESYNTH_SMOKE_SECONDS=N` overrides the duration). Expected clean output
reaches the `Transport started` log line and does not contain any of these
regression strings:

- `UGen not installed`
- `SynthDef not found`
- `LocalBuf tried to allocate too many local buffers`
- `Too many grains`

For the full live command with watching/API/default JACK behavior, run:

```bash
RUST_LOG=info ./target/release/vibe examples/spectral_resynth_rack/main.vibe
```

## Topology

`main.vibe` instantiates one public spectral analyzer oscillator voice. The `spectral_analyzer_osc`
synthdef contains both the real FFT/BinData analyzer and the 64-partial additive
bank; this demo runs it as an array oscillator (mode = 2.0) with the built-in
fallback spectrum. Its clean sine is recorded into a four-second mono scratch
tape through granular sampler's `overdub` input, and granular sampler granulates that tape.

spectral analyzer oscillator's odd, sub and even outputs and granular sampler's granular output feed
crossfade pan mixer's four named inputs: channel 1 fades between odd and sub, channel 2
between even and the grains. The crossfade pan mixer output runs through stereo peak filter, dual low-pass gate, and color delay; color delay is the
final processor on the main rack material before the rack group reaches the
main bus. Phase-locked clock, cartesian sequencer, dual function generator, and chaos random generator run as control-rate voices that
clock and bend the source, blend, filter, gate, and delay parameters. All
running voices live in the single `rack` group.

A port that is patched into another module's input still feeds its group by
default. The patch therefore mutes every intermediate tap (`.mute()` keeps the
cable), so only color delay's output reaches the mix.

```text
SOURCE LAYER
  spectral_analyzer_osc_voice (mode=2.0 array)
                              --+--> sine ----> granular sampler overdub input (records the tape)
                                +--> odd -----> crossfade pan mixer ch1_a
                                +--> sub -----> crossfade pan mixer ch1_b
                                +--> even ----> crossfade pan mixer ch2_a
  sampler (granular, scratch tape) ---> left ---> crossfade pan mixer ch2_b

MODULATION LAYER (kr)
  phase-locked clock -> cartesian sequencer clocks, dual function generator triggers, granular sampler clk, color delay repeats
  cartesian sequencer  -> spectral analyzer oscillator pitch, granular sampler segment_select, stereo peak filter stereo_spread
  dual function generator -> granular sampler grain_size/grain_overlap, spectral analyzer oscillator array_row/array_column, stereo peak filter Q, dual low-pass gate ctrl
  chaos random generator -> spectral analyzer oscillator partials, crossfade pan mixer fade, stereo peak filter cutoff, color delay color

STEREO PROCESSOR CHAIN
  crossfade pan mixer -> stereo peak filter -> dual low-pass gate -> color delay -> rack group -> main bus
```

## Live-Tweak Quick Reference

These are the most useful parameters to edit while the patch is running (the file is watched by default):

| Voice | Params | What changes |
|---|---|---|
| `sampler` | `segment_select`, `speed`, `grain_size`, `scan`, `grain_overlap` | Source segment position, speed, grain size, and smear. |
| `spectral_analyzer_osc_voice` | `freq`, `v_oct`, `partials`, `array_row`, `array_column`, `amp` | Tuning (Hz), 1V/oct transposition CV, partial density, articulation, and spectral motion. |
| `wog` | `rate`, `depth_v`, `chaos` | Amount and speed of random drift across the whole rack. |
| `env` | `rise1`, `fall1`, `rise4`, `fall4`, `cycle1`, `cycle4` | Envelope/LFO timing for grain, FM, Q, and gate movement. |
| `blend` | `ch1_gain`, `ch2_gain`, `aux_gain`, `level` | Balance between the odd/sub channel and the even/granular channel. |
| `filt` | `cutoff`, `q`, `stereo_spread`, `mode`, `mix` | Brightness, stereo filter spread, resonance, and filter output flavor. |
| `vca` | `ctrl1`, `ctrl2`, `strike_level`, `strike_decay` | Low-pass gate openness and pluck decay. |
| `echo` | `time`, `range`, `repeats`, `stereo_offset`, `color`, `diffusion`, `mix` | Delay range, feedback, stereo time offset, tone, diffusion, and wet level. |

## Limits

The modules provide useful signal roles, named routing surfaces, stable
imports, and musical behavior. What each one offers:

- Granular sampler uses an evenly divided buffer-backed tape. Arbitrary segment
  markers and file-backed tape storage are not available.
- Spectral analyzer oscillator is one FFT/BinData analyzer plus a 64-partial
  additive bank with bilinear array interpolation. It has no oscillator sync,
  no noise modes, and one side per voice (instantiate two voices for a pair).
- Dual function generator, phase-locked clock, cartesian sequencer, chaos random generator, pressure pads, and CV router are control-rate voices.
  They provide CV routing roles at control rate only; audio-rate patching is
  not available.
- Crossfade pan mixer, stereo peak filter, dual low-pass gate, and color delay are named-input stereo
  processors. The stereo peak filter exposes one selected output, the dual
  low-pass gate exposes the stereo sum only, and the color delay has no
  freeze, channel-swap or clock-sync ports.
- Named spectral analyzer oscillator analysis and granular sampler overdub inputs must be patched
  explicitly. Unpatched named inputs are silent rather than falling back to a
  hardware input.

For module-by-module caveats, see
[`../../kb/spectral-resynth-rack-implementation-status.md`](../../kb/spectral-resynth-rack-implementation-status.md).
